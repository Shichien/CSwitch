mod app;
mod codex_process;
mod config;
mod desktop;
mod gateway;
mod gateway_transform;
mod message_ids;
mod model_catalog;
mod network;
mod oauth;
mod operation_lock;
mod profiles;
mod progress;
mod project_sync;
mod provider_import;
mod provider_sync;
mod provider_usage;
mod sse;
mod tray;
mod upstream;

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    if gateway::run_from_args(std::env::args())? {
        return Ok(());
    }
    desktop::run()
}

mod official_accounts;
