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
use std::path::{Path, PathBuf};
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
    /// The node commands are written to.
    writer: File,
    /// Every node of the mouse. A reply can arrive on another interface
    /// than the one the command went out on, so all of them are read.
    readers: Vec<File>,
    reader_paths: Vec<PathBuf>,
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
fn command_nodes(id: DeviceId) -> Vec<PathBuf> {
    hidraw::nodes_for(id)
        .into_iter()
        .filter(|node| {
            hidraw::report_descriptor(node).is_some_and(|d| protocol::is_command_interface(&d))
        })
        .collect()
}

/// Opens every node of the mouse for reading.
fn open_readers(id: DeviceId) -> Result<(Vec<File>, Vec<PathBuf>), String> {
    let mut readers = Vec::new();
    let mut paths = Vec::new();
    for path in hidraw::nodes_for(id) {
        match hidraw::open(&path) {
            Ok(node) => {
                readers.push(node);
                paths.push(path);
            }
            Err(hidraw::OpenError::Denied) => return Err(hidraw::denied_message(&path)),
            Err(hidraw::OpenError::Other) => {}
        }
    }
    Ok((readers, paths))
}

/// Opens a command node as the writer, with every node as a reader.
fn open_with_writer(path: &Path, id: DeviceId, max_dpi: u32) -> Result<CorsairNxp, String> {
    let writer = match hidraw::open(path) {
        Ok(node) => node,
        Err(hidraw::OpenError::Denied) => return Err(hidraw::denied_message(path)),
        Err(hidraw::OpenError::Other) => return Err(format!("cannot open {}", path.display())),
    };
    let (readers, reader_paths) = open_readers(id)?;
    Ok(CorsairNxp {
        writer,
        readers,
        reader_paths,
        max_dpi,
        last: None,
        reconnecting: false,
    })
}

pub(crate) fn open(id: DeviceId) -> Result<Option<CorsairNxp>, String> {
    let Some(max_dpi) = max_dpi(id) else {
        return Ok(None);
    };
    let mut denied = None;
    for path in command_nodes(id) {
        let mut device = match open_with_writer(&path, id, max_dpi) {
            Ok(device) => device,
            Err(error) => {
                if error.starts_with("no permission") {
                    denied = Some(error);
                }
                continue;
            }
        };
        if device
            .ident()
            .is_ok_and(|ident| ident.device_type == protocol::TYPE_MOUSE)
        {
            return Ok(Some(device));
        }
    }
    match denied {
        Some(error) => Err(error),
        None => Ok(None),
    }
}

impl CorsairNxp {
    fn send(&mut self, packet: &[u8; PACKET_LENGTH]) -> Result<(), String> {
        self.writer
            .write_all(&protocol::frame(packet))
            .map_err(|error| format!("cannot write to the mouse: {error}"))?;
        thread::sleep(COMMAND_GAP);
        Ok(())
    }

    /// Sends a read and waits for its reply on any node. `seen` is called
    /// with every report that arrives meanwhile, for diagnostics.
    fn read_from(
        &mut self,
        request: &[u8; PACKET_LENGTH],
        mut seen: impl FnMut(&Path, &[u8]),
    ) -> Result<(PathBuf, Vec<u8>), String> {
        self.send(request)?;
        let deadline = Instant::now() + REPLY_TIMEOUT;
        let paths = &self.reader_paths;
        hidraw::read_until(&mut self.readers, deadline, |index, report| {
            seen(&paths[index], report);
            protocol::answers(request, report).then(|| (paths[index].clone(), report.to_vec()))
        })?
        .ok_or_else(|| "the mouse did not answer".into())
    }

    /// Sends a read and waits for its reply.
    fn read(&mut self, request: &[u8; PACKET_LENGTH]) -> Result<Vec<u8>, String> {
        self.read_from(request, |_, _| {}).map(|(_, reply)| reply)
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
            has_extra_buttons: true,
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

    /// Software mode with every button routed as an ordinary HID button:
    /// tested on the M65 PRO RGB, where DPI up, DPI down and sniper then
    /// arrive as mouse buttons 6, 7 and 8 and the mouse's DPI stays put.
    /// Hardware mode, which the mouse also starts in, gives them back.
    fn set_extra_buttons(&mut self, take_over: bool) -> Result<(), String> {
        if self.reconnecting {
            // The mouse is reconnecting after a report rate change and
            // starts in hardware mode; the next connect applies this.
            return Ok(());
        }
        self.send(&protocol::set_software_mode(take_over))?;
        if take_over {
            self.send(&protocol::set_button_routing(
                &[protocol::ROUTE_HID; protocol::ROUTED_BUTTONS],
            ))?;
        }
        Ok(())
    }
}

/// A read-only report of what this backend sees for a Corsair mouse, for
/// someone testing a mouse that nobody here has: every hidraw node, the
/// vendor interfaces' report descriptors, and for each vendor interface
/// what arrives on any node after sending it the identification request.
pub(crate) fn diagnose(id: DeviceId) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let nodes = hidraw::nodes_for(id);
    if nodes.is_empty() {
        let _ = writeln!(out, "no hidraw nodes for {id}");
    }
    let mut vendor_nodes = Vec::new();
    for path in &nodes {
        let descriptor = hidraw::report_descriptor(path).unwrap_or_default();
        let vendor = protocol::is_command_interface(&descriptor);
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
            if let Some(version) = hidraw::usb_device_version(path) {
                let _ = writeln!(out, "  USB device version (firmware): {version}");
            }
            let _ = writeln!(out, "  report descriptor: {}", hex(&descriptor));
            vendor_nodes.push(path.clone());
        }
    }
    let _ = writeln!(out, "(keep the mouse still: movement shows up below)");
    for path in vendor_nodes {
        let _ = writeln!(out, "sending identification to {}:", path.display());
        let mut device = match open_with_writer(&path, id, 0) {
            Ok(device) => device,
            Err(error) => {
                let _ = writeln!(out, "  {error}");
                continue;
            }
        };
        let mut shown = 0;
        let result = device.read_from(&protocol::get_ident(), |from, report| {
            if shown < 8 {
                shown += 1;
                let _ = writeln!(out, "  received on {}: {}", from.display(), hex(report));
            }
        });
        match result {
            Ok((from, reply)) => {
                let _ = writeln!(out, "  identification reply came on {}", from.display());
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
    out
}

fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// An experiment for finding out how the sniper and DPI buttons can reach
/// mousekit: switches the mouse to software mode with every button routed
/// as an ordinary HID button, asks for one button at a time, and reports
/// which report each press shows up in and whether the mouse's DPI changed.
/// Puts the mouse back in hardware mode at the end.
pub(crate) fn button_test(
    id: DeviceId,
    phase_length: Duration,
    print: &mut dyn FnMut(&str),
) -> Result<(), String> {
    let mut device = open(id)?.ok_or("no supported, connected Corsair mouse with that ID")?;
    device.set_extra_buttons(true)?;
    let result = (|| {
        for button in ["sniper", "DPI up", "DPI down"] {
            let before = device.current_dpi()?;
            print(&format!(
                "\n== press and release {button}, twice, without moving the mouse ({} s)",
                phase_length.as_secs()
            ));
            watch_buttons(&mut device, phase_length, print)?;
            let after = device.current_dpi()?;
            print(&format!("   mouse DPI before {before}, after {after}"));
        }
        Ok::<(), String>(())
    })();
    device.set_extra_buttons(false)?;
    result?;
    print("\nback in hardware mode: the DPI buttons should change DPI again");
    Ok(())
}

/// Mouse button names by bit, in the order the mouse numbers them.
const BUTTON_NAMES: [&str; 8] = [
    "left", "right", "middle", "back", "forward", "DPI up", "DPI down", "sniper",
];

/// Prints the button bytes of every mouse (0x01) or Corsair (0x03) report
/// whose buttons differ from the last one of its kind. Movement alone is
/// not printed.
fn watch_buttons(
    device: &mut CorsairNxp,
    phase_length: Duration,
    print: &mut dyn FnMut(&str),
) -> Result<(), String> {
    let deadline = Instant::now() + phase_length;
    let paths = device.reader_paths.clone();
    let mut last: std::collections::HashMap<(usize, u8), Vec<u8>> = Default::default();
    hidraw::read_until(&mut device.readers, deadline, |index, report| {
        let kind = match report.first() {
            Some(0x01) => "mouse report 0x01",
            Some(0x03) => "Corsair report 0x03",
            _ => return None::<()>,
        };
        let buttons = report.get(1..5).unwrap_or_default().to_vec();
        if last.get(&(index, report[0])) != Some(&buttons) {
            let held: Vec<&str> = (0..32)
                .filter(|bit| {
                    buttons
                        .get(bit / 8)
                        .is_some_and(|byte| byte & (1 << (bit % 8)) != 0)
                })
                .map(|bit| BUTTON_NAMES.get(bit).copied().unwrap_or("unknown"))
                .collect();
            print(&format!(
                "   {} {kind}: buttons {} (held: {})",
                paths[index].display(),
                buttons
                    .iter()
                    .map(|byte| format!("{byte:08b}"))
                    .collect::<Vec<_>>()
                    .join(" "),
                if held.is_empty() {
                    "none".to_string()
                } else {
                    held.join(", ")
                }
            ));
            last.insert((index, report[0]), buttons);
        }
        None
    })?;
    Ok(())
}
