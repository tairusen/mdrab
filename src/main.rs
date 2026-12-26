//! mdrab: multi-device remote audio bridge.
//!
//! Sends audio from one computer's input device to another computer, where it
//! shows up as a microphone. Run it on both machines and point one at the
//! other.

mod audio;
mod discovery;
mod engine;
mod gui;
mod jitter;
mod link;
mod resample;
mod rtp;
mod settings;

fn main() -> eframe::Result<()> {
    // No options to parse beyond these two: the program is its window.
    const USAGE: &str = "mdrab - multi-device remote audio bridge

Usage: mdrab            open the window
       mdrab --help     show this text
       mdrab --version  show the version
";
    match std::env::args().nth(1).as_deref() {
        Some("--help" | "-h") => {
            #[allow(clippy::print_stdout)]
            {
                print!("{USAGE}");
            }
            Ok(())
        }
        Some("--version" | "-V") => {
            #[allow(clippy::print_stdout)]
            {
                println!("mdrab {}", env!("CARGO_PKG_VERSION"));
            }
            Ok(())
        }
        _ => {
            let (settings, note) = settings::load();
            gui::run(settings, note)
        }
    }
}
