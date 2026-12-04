//! Corsair's "NXP" protocol (mice from about 2015 to 2019, such as the M65
//! PRO RGB and M65 RGB Elite), as pure functions: building packets and taking replies apart.
//! No device access here, so all of it is unit-tested.
//!
//! Every command is a fixed 64-byte packet on the mouse's vendor-specific
//! HID interface (usage page 0xFFC2). The first byte says whether it sets
//! (0x07) or reads (0x0e) a field, the second names the field, and a read's
//! reply starts by echoing those bytes.
//!
//! Written from the packet layouts that ckb-next documents; no code was
//! taken from it.

pub const PACKET_LENGTH: usize = 64;

const SET: u8 = 0x07;
const GET: u8 = 0x0e;

const FIELD_IDENT: u8 = 0x01;
const FIELD_SPECIAL: u8 = 0x04;
const FIELD_BUTTON_ROUTING: u8 = 0x40;
const FIELD_POLL_RATE: u8 = 0x0a;
const FIELD_MOUSE: u8 = 0x13;

// Subcommands of FIELD_MOUSE.
const MOUSE_STAGE: u8 = 0x02;
const MOUSE_STAGE_MASK: u8 = 0x05;
/// The DPI of stage N is subcommand 0xd0 + N.
const MOUSE_STAGE_DPI: u8 = 0xd0;

/// The mouse has six DPI stages. Stage 0 is the one the sniper button
/// holds; the DPI buttons cycle through the enabled stages from 1 up.
pub const STAGE_COUNT: u8 = 6;
pub const SNIPER_STAGE: u8 = 0;
/// The stage mousekit puts its DPI in.
pub const MOUSEKIT_STAGE: u8 = 1;

/// Whether a FIELD_MOUSE value is the live one or the copy stored in the
/// mouse's memory, which is what it starts with after power-on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Store {
    Live = 0,
    Saved = 1,
}

/// The device type byte of the identification reply for a mouse.
pub const TYPE_MOUSE: u8 = 0xc1;

/// What the hidraw node needs written: a report ID of 0 (the interface
/// has no numbered reports, and the kernel drops the 0) and the packet.
pub fn frame(packet: &[u8; PACKET_LENGTH]) -> [u8; PACKET_LENGTH + 1] {
    let mut framed = [0u8; PACKET_LENGTH + 1];
    framed[1..].copy_from_slice(packet);
    framed
}

fn packet(bytes: &[u8]) -> [u8; PACKET_LENGTH] {
    let mut packet = [0u8; PACKET_LENGTH];
    packet[..bytes.len()].copy_from_slice(bytes);
    packet
}

/// Asks for firmware identification.
pub fn get_ident() -> [u8; PACKET_LENGTH] {
    packet(&[GET, FIELD_IDENT])
}

/// Asks which DPI stage is selected.
pub fn get_stage(store: Store) -> [u8; PACKET_LENGTH] {
    packet(&[GET, FIELD_MOUSE, MOUSE_STAGE, store as u8])
}

/// Asks for the DPI of one stage.
pub fn get_stage_dpi(stage: u8, store: Store) -> [u8; PACKET_LENGTH] {
    packet(&[GET, FIELD_MOUSE, MOUSE_STAGE_DPI + stage, store as u8])
}

/// Sets the live DPI of one stage, the same on both axes.
pub fn set_stage_dpi(stage: u8, dpi: u16) -> [u8; PACKET_LENGTH] {
    assert!(stage < STAGE_COUNT);
    let [low, high] = dpi.to_le_bytes();
    // Byte 4 is 1 when X and Y differ; they never do here.
    packet(&[
        SET,
        FIELD_MOUSE,
        MOUSE_STAGE_DPI + stage,
        Store::Live as u8,
        0,
        low,
        high,
        low,
        high,
    ])
}

/// Sets which stages the DPI buttons may select (bit N = stage N).
pub fn set_stage_mask(mask: u8) -> [u8; PACKET_LENGTH] {
    packet(&[SET, FIELD_MOUSE, MOUSE_STAGE_MASK, Store::Live as u8, mask])
}

/// Selects a DPI stage.
pub fn set_stage(stage: u8) -> [u8; PACKET_LENGTH] {
    assert!(stage < STAGE_COUNT);
    packet(&[SET, FIELD_MOUSE, MOUSE_STAGE, Store::Live as u8, stage])
}

/// Sets the report interval. The mouse disconnects and reconnects after.
pub fn set_poll_interval(ms: u8) -> [u8; PACKET_LENGTH] {
    packet(&[SET, FIELD_POLL_RATE, 0, 0, ms])
}

/// Who handles the sniper and DPI buttons. In hardware mode the mouse does
/// (they change its DPI and send nothing); in software mode it leaves them
/// to the host. The mouse starts in hardware mode when it powers on.
pub fn set_software_mode(software: bool) -> [u8; PACKET_LENGTH] {
    packet(&[SET, FIELD_SPECIAL, if software { 0x02 } else { 0x01 }])
}

/// Report a button as an ordinary HID mouse button.
pub const ROUTE_HID: u8 = 0x80;
/// Report a button in Corsair's own report (ID 0x03) on the vendor
/// interface.
pub const ROUTE_CORSAIR: u8 = 0x40;
/// How many buttons the routing packet covers. Mouse buttons are numbered
/// from 1: left, right, middle, back, forward, DPI up, DPI down, sniper.
pub const ROUTED_BUTTONS: usize = 20;

/// Says where each button's presses go, `routes[n]` for button n + 1.
/// Only has an effect in software mode.
pub fn set_button_routing(routes: &[u8; ROUTED_BUTTONS]) -> [u8; PACKET_LENGTH] {
    let mut packet = packet(&[SET, FIELD_BUTTON_ROUTING, ROUTED_BUTTONS as u8, 0]);
    for (index, route) in routes.iter().enumerate() {
        packet[4 + index * 2] = index as u8 + 1;
        packet[5 + index * 2] = *route;
    }
    packet
}

/// Whether `reply` answers the read `request`: it must echo the request's
/// first four bytes (the identification reply only the first two).
pub fn answers(request: &[u8; PACKET_LENGTH], reply: &[u8]) -> bool {
    let echoed = if request[1] == FIELD_IDENT { 2 } else { 4 };
    reply.len() >= PACKET_LENGTH && reply[..echoed] == request[..echoed]
}

/// The useful parts of the identification reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ident {
    /// Firmware version as the mouse reports it, 0x0120 meaning 1.20.
    pub firmware: u16,
    pub vendor: u16,
    pub product: u16,
    /// Current report rate in Hz, or `None` if the byte is not one we know.
    pub polling_hz: Option<u32>,
    pub device_type: u8,
}

pub fn parse_ident(reply: &[u8]) -> Option<Ident> {
    if reply.len() < PACKET_LENGTH || reply[..2] != [GET, FIELD_IDENT] {
        return None;
    }
    let word = |at: usize| u16::from_le_bytes([reply[at], reply[at + 1]]);
    Some(Ident {
        firmware: word(8),
        vendor: word(12),
        product: word(14),
        polling_hz: rate_hz(reply[16]),
        device_type: reply[20],
    })
}

/// "1.20" for 0x0120.
pub fn firmware_text(version: u16) -> String {
    format!("{:x}.{:02x}", version >> 8, version & 0xff)
}

/// The stage number in a [`get_stage`] reply.
pub fn parse_stage(reply: &[u8]) -> Option<u8> {
    reply.get(4).copied().filter(|stage| *stage < STAGE_COUNT)
}

/// The X DPI in a [`get_stage_dpi`] reply.
pub fn parse_stage_dpi(reply: &[u8]) -> Option<u32> {
    let dpi = u16::from_le_bytes([*reply.get(5)?, *reply.get(6)?]);
    (dpi > 0).then_some(u32::from(dpi))
}

/// Report rates the protocol can set, ascending.
pub const RATES_HZ: [u32; 4] = [125, 250, 500, 1000];

fn rate_hz(interval_ms: u8) -> Option<u32> {
    matches!(interval_ms, 1 | 2 | 4 | 8).then(|| 1000 / u32::from(interval_ms))
}

pub fn interval_ms(hz: u32) -> Option<u8> {
    [1u8, 2, 4, 8]
        .into_iter()
        .find(|ms| 1000 / u32::from(*ms) == hz)
}

/// The DPI values offered for a sensor with this maximum. The protocol has
/// no query for them; the sensor accepts any value, so offer every 50 from
/// 100 (the steps the G502 uses too, and they include the GUI's presets).
pub fn dpi_values(max: u32) -> Vec<u32> {
    (100..=max).step_by(50).collect()
}

/// Whether a HID report descriptor declares Corsair's vendor usage page
/// 0xFFC2 (the item `06 C2 FF`), which marks the node that takes commands.
pub fn is_command_interface(descriptor: &[u8]) -> bool {
    descriptor.windows(3).any(|item| item == [0x06, 0xc2, 0xff])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packets_have_the_documented_layout() {
        let dpi = set_stage_dpi(1, 1600);
        assert_eq!(
            dpi[..9],
            [0x07, 0x13, 0xd1, 0x00, 0x00, 0x40, 0x06, 0x40, 0x06]
        );
        assert!(dpi[9..].iter().all(|byte| *byte == 0));
        assert_eq!(set_stage_mask(0b11)[..5], [0x07, 0x13, 0x05, 0x00, 0x03]);
        assert_eq!(set_stage(1)[..5], [0x07, 0x13, 0x02, 0x00, 0x01]);
        assert_eq!(set_poll_interval(1)[..5], [0x07, 0x0a, 0x00, 0x00, 0x01]);
        assert_eq!(get_ident()[..3], [0x0e, 0x01, 0x00]);
        assert_eq!(
            get_stage_dpi(3, Store::Saved)[..4],
            [0x0e, 0x13, 0xd3, 0x01]
        );
        assert_eq!(get_stage(Store::Live)[..4], [0x0e, 0x13, 0x02, 0x00]);
    }

    #[test]
    fn mode_and_routing_packets() {
        assert_eq!(set_software_mode(true)[..3], [0x07, 0x04, 0x02]);
        assert_eq!(set_software_mode(false)[..3], [0x07, 0x04, 0x01]);
        let mut routes = [ROUTE_CORSAIR; ROUTED_BUTTONS];
        routes[0] = ROUTE_HID;
        let routing = set_button_routing(&routes);
        assert_eq!(routing[..8], [0x07, 0x40, 20, 0x00, 1, 0x80, 2, 0x40]);
        assert_eq!(routing[42..44], [20, 0x40]);
        assert!(routing[44..].iter().all(|byte| *byte == 0));
    }

    #[test]
    fn frames_start_with_report_id_zero() {
        let framed = frame(&get_ident());
        assert_eq!(framed.len(), 65);
        assert_eq!(framed[..3], [0x00, 0x0e, 0x01]);
    }

    #[test]
    fn replies_must_echo_the_request() {
        let request = get_stage_dpi(1, Store::Live);
        let mut reply = [0u8; 64];
        reply[..7].copy_from_slice(&[0x0e, 0x13, 0xd1, 0x00, 0x00, 0x20, 0x03]);
        assert!(answers(&request, &reply));
        assert_eq!(parse_stage_dpi(&reply), Some(800));
        // Another stage's answer, the saved copy, or a button report.
        reply[2] = 0xd2;
        assert!(!answers(&request, &reply));
        reply[2] = 0xd1;
        reply[3] = 0x01;
        assert!(!answers(&request, &reply));
        assert!(!answers(&request, &[0x03, 0, 0, 0]));
        // Identification only echoes the field.
        let mut ident = [0u8; 64];
        ident[..2].copy_from_slice(&[0x0e, 0x01]);
        ident[2] = 0x55;
        assert!(answers(&get_ident(), &ident));
    }

    #[test]
    fn identification_decodes() {
        let mut reply = [0u8; 64];
        reply[..2].copy_from_slice(&[0x0e, 0x01]);
        reply[8..10].copy_from_slice(&[0x05, 0x03]);
        reply[12..16].copy_from_slice(&[0x1c, 0x1b, 0x5a, 0x1b]);
        reply[16] = 2;
        reply[20] = 0xc1;
        let ident = parse_ident(&reply).unwrap();
        assert_eq!(
            ident,
            Ident {
                firmware: 0x0305,
                vendor: 0x1b1c,
                product: 0x1b5a,
                polling_hz: Some(500),
                device_type: TYPE_MOUSE,
            }
        );
        assert_eq!(firmware_text(ident.firmware), "3.05");
        reply[16] = 3;
        assert_eq!(parse_ident(&reply).unwrap().polling_hz, None);
        assert_eq!(parse_ident(&reply[..10]), None);
    }

    #[test]
    fn rates_and_dpi_values() {
        assert_eq!(interval_ms(1000), Some(1));
        assert_eq!(interval_ms(125), Some(8));
        assert_eq!(interval_ms(333), None);
        for hz in RATES_HZ {
            assert_eq!(rate_hz(interval_ms(hz).unwrap()), Some(hz));
        }
        let values = dpi_values(18000);
        assert_eq!(values.first(), Some(&100));
        assert_eq!(values.last(), Some(&18000));
        assert!(
            [400, 800, 1600, 3200]
                .iter()
                .all(|dpi| values.contains(dpi))
        );
    }

    #[test]
    fn command_interface_is_found_by_usage_page() {
        // Usage Page (0xFFC2), Usage (0x03), Collection (Application) ...
        let vendor = [0x06, 0xc2, 0xff, 0x09, 0x03, 0xa1, 0x01];
        // Usage Page (Generic Desktop), Usage (Mouse) ...
        let mouse = [0x05, 0x01, 0x09, 0x02, 0xa1, 0x01];
        assert!(is_command_interface(&vendor));
        assert!(!is_command_interface(&mouse));
    }
}
