fn main() -> anyhow::Result<std::process::ExitCode> {
    match rfrpc::run_cli() {
        Ok(()) => Ok(std::process::ExitCode::SUCCESS),
        Err(error) => {
            #[cfg(any(unix, windows))]
            let local = error.is::<rfrp_native::local::EndpointUnavailable>();
            #[cfg(not(any(unix, windows)))]
            let local = false;
            if local || matches!(error.downcast_ref::<rfrp_management::Error>(), Some(rfrp_management::Error::Unavailable)) {
                eprintln!("Error: {error:#}");
                Ok(std::process::ExitCode::from(3))
            } else {
                Err(error)
            }
        }
    }
}
