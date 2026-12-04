// Hide the console window on Windows release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    if agentmeter_antigravity::capture_if_requested() {
        return;
    }
    // `agentmeter statusline | hook | mcp | refresh | snippet | help`: the command line for
    // Claude Code. It answers from the app's data and ends, without starting the app (or
    // waking the one that is running).
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    if args.first().is_some_and(|a| agentmeter_cli::is_command(a)) {
        attach_console();
        std::process::exit(agentmeter_cli::run(&args));
    }
    agentmeter_lib::run();
}

/// A release build is a GUI program on Windows, with no console of its own: borrow the
/// terminal it was started from, so what it prints shows there. Output that is piped (as
/// Claude Code does for status lines, hooks and MCP servers) arrives either way.
#[cfg(windows)]
fn attach_console() {
    use windows_sys::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
    // SAFETY: a plain Win32 call without pointers; failing (no parent console, or one is
    // already attached) changes nothing.
    unsafe {
        AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

#[cfg(not(windows))]
fn attach_console() {}
