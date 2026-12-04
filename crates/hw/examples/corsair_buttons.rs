//! An experiment for the sniper and DPI buttons of a Corsair mouse: puts it
//! in software mode with every button routed as an ordinary HID button,
//! asks for each button in turn, prints which report its presses arrive in
//! and whether the mouse's DPI changed, and puts it back in hardware mode.
//!
//!     cargo run -p mousekit-hw --example corsair_buttons -- 1b1c:1b2e
//!
//! If it is interrupted, unplug and replug the mouse to restore it.

use std::time::Duration;

fn main() {
    let Some(id) = std::env::args()
        .nth(1)
        .and_then(|text| text.parse::<mousekit_core::DeviceId>().ok())
    else {
        eprintln!("usage: corsair_buttons VENDOR:PRODUCT   (for example 1b1c:1b2e)");
        std::process::exit(2);
    };
    let result = mousekit_hw::corsair_button_test(id, Duration::from_secs(6), &mut |line| {
        println!("{line}")
    });
    if let Err(error) = result {
        eprintln!("error: {error}");
        eprintln!("if the DPI buttons no longer change DPI, unplug and replug the mouse");
        std::process::exit(1);
    }
}
