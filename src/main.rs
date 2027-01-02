plugin_toolkit::instrument::bootstrap!();
use plugin_toolkit::plugin::PluginServer;

fn main() -> plugin_toolkit::anyhow::Result<()> {
    if nut::notify::invoked_as_handler(&std::env::args().next().unwrap_or_default()) {
        nut::notify::run();
        std::process::exit(0);
    }
    nut::notify::ensure_installed_at_startup();
    let upsd_host =
        nut::ups::upsd_host_from_env(std::env::var(nut::ups::UPSD_HOST_ENV).ok().as_deref());
    PluginServer::named(nut::PROVIDER, plugin_toolkit::plugin_version!())
        .service(nut::NutBackend::new(nut::PROVIDER))
        .diagnostics(nut::registration::NutDiagnostics {
            upsd_host: upsd_host.clone(),
        })
        .ups(nut::registration::NutUps { upsd_host })
        .serve()
}
