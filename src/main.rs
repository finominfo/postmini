#![cfg_attr(all(windows, not(debug_assertions), not(feature = "console")), windows_subsystem = "windows")]
// the CLI-only build leaves out the GUI, and with it the only users of some shared helpers
#![cfg_attr(feature = "console", allow(dead_code))]

mod auth;
mod cli;
mod codegen;
mod http;
mod importer;
mod mock;
mod model;
mod prepare;
mod runner;
mod script;
mod settings;
mod storage;
#[cfg(not(feature = "console"))]
mod ui;
mod vars;
mod ws;

#[cfg(not(any(feature = "gui", feature = "console")))]
compile_error!("build with the default `gui` feature, or with `--no-default-features --features console` for postmini-cli");
#[cfg(all(feature = "gui", feature = "console"))]
compile_error!("the `console` build has no GUI: use `--no-default-features --features console`");

/// `--no-default-features --features console` builds postmini-cli: the collection runner only. The GUI module is not
/// compiled in, so the toolkit, fonts and image decoders are left out of the executable.
#[cfg(feature = "console")]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(cli::main(args));
}

#[cfg(not(feature = "console"))]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if !args.is_empty() && !args[0].starts_with("--open") {
        #[cfg(windows)]
        unsafe {
            // GUI subsystem binary: attach to the parent console so CLI output is visible
            windows_sys::Win32::System::Console::AttachConsole(windows_sys::Win32::System::Console::ATTACH_PARENT_PROCESS);
        }
        let code = cli::main(args);
        std::process::exit(code);
    }
    if let Err(e) = ui::run() {
        eprintln!("postmini: {e}");
        std::process::exit(1);
    }
}
