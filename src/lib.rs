mod cli;
pub mod config;
pub mod curve;
mod daemon;
pub mod discover;
mod logging;
mod report;
pub mod runstate;
pub mod ses;
pub mod sg;
pub mod smart;
mod tui;

pub use cli::run;

#[cfg(test)]
mod tests {
    #[test]
    fn logging_ignores_a_broken_stderr_sink() {
        crate::logging::log_to(&mut BrokenStderr, format_args!("SES warning"));
    }

    struct BrokenStderr;

    impl std::io::Write for BrokenStderr {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
}
