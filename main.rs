#![windows_subsystem = "windows"]

mod win_shell;

use log::{error, info, warn};
use log4rs::{
    append::file::FileAppender,
    config::{Appender, Root},
    encode::pattern::PatternEncoder,
    Config,
};

use std::env;
use std::path::Path;
use std::process::Command;

// Check if the executable is MSYS2 or Git Bash that needs CHERE_INVOKING
fn is_msys_or_gitbash(exe_path: &str) -> bool {
    let exe_lower = exe_path.to_lowercase();
    let file_name = Path::new(&exe_lower)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");

    matches!(file_name,
        "clang64.exe" |
        "clangarm64.exe" |
        "mingw64.exe" |
        "msys.exe" |
        "ucrt64.exe"
    )
}

/// Launch the target executable, optionally inside `dir`.
fn launch(target_exe: &str, target_args: &[String], dir: Option<&Path>) {
    let mut cmd = Command::new(target_exe);
    cmd.args(target_args);
    if let Some(dir) = dir {
        cmd.current_dir(dir);
    }

    // MSYS2/Git Bash would otherwise cd to the home directory; CHERE_INVOKING keeps the cwd.
    if is_msys_or_gitbash(target_exe) {
        cmd.env("CHERE_INVOKING", "1")
            .env("MSYS2_PATH_TYPE", "inherit");
    }

    match cmd.spawn() {
        Ok(child) => info!(
            "Successfully launched {} with PID: {} (dir: {:?})",
            target_exe,
            child.id(),
            dir
        ),
        Err(e) => error!("Failed to launch {} (dir: {:?}): {:?}", target_exe, dir, e),
    }
}

fn main() {
    // Create a custom JSON encoder
    let json_encoder = Box::new(PatternEncoder::new("{d} [{l}] - {m}{n}"));

    // Create a file appender with the custom encoder
    let file_appender = FileAppender::builder()
        .encoder(json_encoder)
        .build("d:\\myproject\\win-dir-forwarder\\logs\\log.txt")
        .unwrap();

    // Create a log configuration with the file appender
    let config = Config::builder()
        .appender(Appender::builder().build("file", Box::new(file_appender)))
        .build(Root::builder().appender("file").build(log::LevelFilter::Info))
        .unwrap();

    // Initialize the logger
    log4rs::init_config(config).unwrap();

    // Parse command line arguments
    let args: Vec<String> = env::args().collect();
    info!("Command line arguments:{}: {:?}", args.len(), args);

    let Some(target_exe) = args.get(1).map(String::as_str) else {
        info!("No target executable specified");
        return;
    };

    let target_args: &[String] = match args.get(2..) {
        Some(args) => args,
        None => &[],
    };

    info!("Target executable: {}", target_exe);
    info!("Target arguments: {:?}", target_args);

    // Resolve the working directory from the active window
    match win_shell::active_directory() {
        Some(dir) => {
            info!("Working directory from active window: {}", dir.display());
            launch(target_exe, target_args, Some(&dir));
        }
        None => {
            warn!("Could not resolve a working directory, launching without one");
            launch(target_exe, target_args, None);
        }
    }
}
