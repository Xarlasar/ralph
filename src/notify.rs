//! Desktop notifications, sent over D-Bus to whatever notification daemon
//! is running (mako, dunst, swaync, a shell's built-in one...). `notify-rust`
//! speaks the protocol directly, so no `notify-send` binary is needed.

use notify_rust::{Notification, Timeout};

pub fn send(summary: &str, body: &str) -> Result<(), String> {
    Notification::new()
        .appname("ralph")
        .summary(summary)
        .body(body)
        .timeout(Timeout::Milliseconds(10_000))
        .show()
        // `.map(|_| ())` drops the handle we don't need; `map_err` turns the
        // library's error into a plain message for the TUI's status line.
        .map(|_| ())
        .map_err(|e| e.to_string())
}
