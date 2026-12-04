//! Finding and reading a mouse's hidraw nodes, shared by the backends.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Instant;

use mousekit_core::DeviceId;
use rustix::event::{PollFd, PollFlags, Timespec, poll};

/// The hidraw nodes belonging to a device ID, found through sysfs so nothing
/// depends on hidraw numbering.
pub(crate) fn nodes_for(id: DeviceId) -> Vec<PathBuf> {
    let wanted = format!("{:08X}:{:08X}", id.vendor, id.product);
    let Ok(entries) = fs::read_dir("/sys/class/hidraw") else {
        return Vec::new();
    };
    let mut nodes: Vec<PathBuf> = entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let uevent = fs::read_to_string(entry.path().join("device/uevent")).ok()?;
            // A line like "HID_ID=0003:0000046D:0000409F" (bus:vendor:product).
            let hid_id = uevent
                .lines()
                .find_map(|line| line.strip_prefix("HID_ID="))?;
            hid_id
                .to_uppercase()
                .ends_with(&wanted)
                .then(|| PathBuf::from("/dev").join(entry.file_name()))
        })
        .collect();
    nodes.sort();
    nodes
}

/// The HID report descriptor of a node such as /dev/hidraw3, from sysfs.
/// Readable without any permission on the node itself.
pub(crate) fn report_descriptor(node: &Path) -> Option<Vec<u8>> {
    let name = node.file_name()?;
    fs::read(
        Path::new("/sys/class/hidraw")
            .join(name)
            .join("device/report_descriptor"),
    )
    .ok()
}

/// The USB device's bcdDevice, such as "0305", for a hidraw node: the HID
/// device's parent is the USB interface, whose parent is the USB device.
pub(crate) fn usb_device_version(node: &Path) -> Option<String> {
    let name = node.file_name()?;
    let text = fs::read_to_string(
        Path::new("/sys/class/hidraw")
            .join(name)
            .join("device/../../bcdDevice"),
    )
    .ok()?;
    Some(text.trim().to_owned())
}

/// Why a node could not be opened.
pub(crate) enum OpenError {
    /// The node exists but we may not open it: the udev rule is missing.
    Denied,
    Other,
}

pub(crate) fn open(node: &Path) -> Result<File, OpenError> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(node)
        .map_err(|error| match error.kind() {
            io::ErrorKind::PermissionDenied => OpenError::Denied,
            _ => OpenError::Other,
        })
}

/// The error for a supported mouse whose node we may not open.
pub(crate) fn denied_message(node: &Path) -> String {
    format!(
        "no permission to open {} (the udev rule needs its hidraw line)",
        node.display()
    )
}

/// Reads reports from any of `nodes` until `accept` returns a value or
/// `deadline` passes. `accept` gets the index of the node each report came
/// from. The nodes also carry other reports (movement, buttons, other
/// programs' replies), which `accept` should reject with `None`.
pub(crate) fn read_until<T>(
    nodes: &mut [File],
    deadline: Instant,
    mut accept: impl FnMut(usize, &[u8]) -> Option<T>,
) -> Result<Option<T>, String> {
    let mut buffer = [0u8; 64];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }
        let timeout = Timespec {
            tv_sec: remaining.as_secs() as i64,
            tv_nsec: remaining.subsec_nanos().into(),
        };
        let mut fds: Vec<PollFd> = nodes
            .iter()
            .map(|node| PollFd::new(node, PollFlags::IN))
            .collect();
        let ready = poll(&mut fds, Some(&timeout))
            .map_err(|error| format!("cannot wait for the mouse: {error}"))?;
        if ready == 0 {
            continue;
        }
        let ready: Vec<usize> = fds
            .iter()
            .enumerate()
            .filter(|(_, fd)| !fd.revents().is_empty())
            .map(|(index, _)| index)
            .collect();
        drop(fds);
        for index in ready {
            let length = nodes[index]
                .read(&mut buffer)
                .map_err(|error| format!("cannot read from the mouse: {error}"))?;
            if let Some(value) = accept(index, &buffer[..length]) {
                return Ok(Some(value));
            }
        }
    }
}
