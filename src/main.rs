#![windows_subsystem = "windows"]

fn main() -> std::process::ExitCode {
    let arguments: Vec<String> = std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
    std::process::ExitCode::from(wind_ios::commands::run(&arguments) as u8)
}
