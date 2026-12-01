fn main() -> std::process::ExitCode {
    match ecopods::cli::run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ecopods: {e:#}");
            std::process::ExitCode::FAILURE
        }
    }
}
