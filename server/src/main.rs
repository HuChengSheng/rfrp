fn main() -> anyhow::Result<std::process::ExitCode> {
    match rfrps::run_cli() {
        Ok(()) => Ok(std::process::ExitCode::SUCCESS),
        #[cfg(any(unix, windows))]
        Err(error) if error.is::<rfrp_native::local::EndpointUnavailable>() => {
            eprintln!("Error: {error:#}");
            Ok(std::process::ExitCode::from(3))
        }
        Err(error) => Err(error),
    }
}
