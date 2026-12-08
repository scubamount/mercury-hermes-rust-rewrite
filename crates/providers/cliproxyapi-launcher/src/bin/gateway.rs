use std::process::ExitCode;

fn main() -> anyhow::Result<ExitCode> {
    hermes_cliproxyapi_plugin::register();
    hermes_gateway::run()
}
