use std::process::ExitCode;

fn main() -> anyhow::Result<ExitCode> {
    hermes_gateway::run()
}
