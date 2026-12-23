#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

#[cfg(windows)]
mod app;
#[cfg(windows)]
mod worker;

#[cfg(windows)]
fn main() {
    if let Err(error) = app::run() {
        // Release builds are GUI-subsystem executables; this remains useful when
        // run from a console during development.
        eprintln!("PhotoLite could not start: {error}");
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("PhotoLite is a native Windows 10 application.");
}
