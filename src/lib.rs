//! nut service backend — Network UPS Tools.
//!
//! Implements `ServiceBackend` so the generic `service.*` tools
//! (deploy/backup/restore/configure/status/connect/sync) drive nut, and a
//! `diagnostics` provider ([`checks`]) that detects and repairs the UPS-side
//! conditions that make a power-loss shutdown hang or lose its evidence. No
//! `#[orca_tool]`s — the only orca dep is `plugin-toolkit`. Modeled on the nfs
//! StorageBackend + the penguin diagnostics provider. See orca/docs/PLUGIN-PROGRAM.md.
#![allow(clippy::disallowed_types)]

use plugin_toolkit::deploy_target::EnvVar;
use plugin_toolkit::route::RoutesPublish;
use plugin_toolkit::serde_json;
use plugin_toolkit::service::{
    BoxFuture, Routes, Runtime, ServiceBackend, ServiceCapability, ServiceError, ServiceStatus,
    WorkloadSpec,
};

pub mod checks;
pub mod client;
pub mod config;
pub mod notify;
pub mod registration;
pub mod ups;

use crate::client::{NutClient, DEFAULT_PORT};
use crate::config::{detect_conf_dir, detect_init, InitSystem, NotifySettings, NutConfig};

/// Registry name this plugin uses across the service + diagnostics domains.
pub const PROVIDER: &str = "nut";

/// Upstream NUT container image. The concrete tag is host/hardware-specific
/// (USB/serial passthrough), so the operator overrides it per deployment; this
/// is the runtime-agnostic default the deploy target renders.
const NUT_IMAGE: &str = "docker.io/instantlinux/nut-upsd:latest";

/// nut backend. Holds only the provider name; per-instance endpoint/creds
/// come from the instance id and `Routes` the generic `service.*` tools hand each op.
#[derive(Debug, Clone)]
pub struct NutBackend {
    provider: &'static str,
}

impl NutBackend {
    pub fn new(provider: &'static str) -> Self {
        Self { provider }
    }
}

impl ServiceBackend for NutBackend {
    fn provider(&self) -> &str {
        self.provider
    }

    /// Runtimes nut can be placed on. `service.deploy` hands the
    /// `workload_spec` below to a matching deploy target — this backend never
    /// drives pct/docker itself (that mechanic lives in the deploy-target domain).
    fn runtimes(&self) -> Vec<Runtime> {
        vec![Runtime::Docker, Runtime::Lxc]
    }

    fn capabilities(&self) -> Vec<ServiceCapability> {
        vec![
            ServiceCapability::Deploy,
            ServiceCapability::Backup,
            ServiceCapability::Restore,
            ServiceCapability::Configure,
            ServiceCapability::Status,
        ]
    }

    fn default_port(&self) -> u16 {
        DEFAULT_PORT
    }

    /// In-workload paths holding config/data. This is ALL nut declares for
    /// backup — the generic pluggable backup (tar for containers/LXC, PBS for
    /// Proxmox guests when available) snapshots these. No backup/restore code
    /// here; those are inherited from ServiceBackend's defaults.
    fn data_paths(&self) -> Vec<String> {
        vec!["/etc/nut".to_string()]
    }

    /// The runtime-agnostic nut workload. NUT runs in one of two roles:
    /// - **netserver** — drives the UPS hardware and serves `upsd` on 3493; the
    ///   host must pass the UPS device through (USB/serial). This is the default.
    /// - **monitor-only client** — no local UPS; watches a remote `upsd`. The
    ///   deployer signals this with `MODE=netclient` on a route, and no
    ///   port is published.
    ///
    /// The concrete UPS device and driver are host-specific and applied via
    /// [`configure`](Self::configure) after launch, so the spec stays portable.
    // `..WorkloadSpec::default()` stays so new core fields do not break the build.
    #[allow(clippy::needless_update)]
    fn workload_spec<'a>(
        &'a self,
        _runtime: Runtime,
        instance: &'a str,
        routes: &'a Routes,
    ) -> BoxFuture<'a, Result<WorkloadSpec, ServiceError>> {
        Box::pin(async move {
            // A monitor-only client publishes no port and needs no device. The
            // mode marker rides a route value (schemeless), read directly.
            let netclient = routes.enabled().any(|r| r.value == "netclient");
            let ports = if netclient {
                Vec::new()
            } else {
                // Binds the literal IP of the lan_v4/lan_v6 route; its port (else
                // the upsd default) keeps multiple instances apart on one host.
                let publish = routes
                    .publish_spec(DEFAULT_PORT)
                    .map_err(|e| ServiceError::Other(format!("nut instance {instance}: {e}")))?;
                vec![publish]
            };
            Ok(WorkloadSpec {
                name: if instance.is_empty() {
                    PROVIDER.to_string()
                } else {
                    instance.to_string()
                },
                image: Some(NUT_IMAGE.to_string()),
                env: vec![EnvVar {
                    key: "MODE".to_string(),
                    value: if netclient { "netclient" } else { "netserver" }.to_string(),
                }],
                // Config lives on a persisted volume; UPS device passthrough is
                // host-specific and layered on by the deploy target/operator.
                mounts: Vec::new(),
                ports,
                // upsmon's `MONITOR ups@localhost` and same-host readers dial
                // 127.0.0.1, which the LAN-only bind does not serve.
                loopback_publish: !netclient,
                ..WorkloadSpec::default()
            })
        })
    }

    /// Apply nut config idempotently. `config` is a JSON [`NutConfig`] (multi-UPS
    /// and monitor-only clients supported); rendering the four `upsd`/`upsmon`
    /// files is deterministic and only rewrites what changed.
    fn configure<'a>(
        &'a self,
        _instance: &'a str,
        _routes: &'a Routes,
        config: &'a str,
    ) -> BoxFuture<'a, Result<(), ServiceError>> {
        Box::pin(async move {
            let invalid =
                |e: serde_json::Error| ServiceError::Other(format!("invalid nut config JSON: {e}"));
            let value: serde_json::Value = serde_json::from_str(config).map_err(invalid)?;
            let has_notify = value.get("notify").is_some();
            let mut cfg: NutConfig = serde_json::from_value(value).map_err(invalid)?;
            if !has_notify {
                cfg.notify = NotifySettings::for_host(
                    detect_init(std::path::Path::new("/")) == InitSystem::Unraid,
                );
            }
            let dir = detect_conf_dir();
            cfg.apply(&dir).map_err(ServiceError::Other)?;
            Ok(())
        })
    }

    /// Real health: connect to `upsd` and summarize every UPS it reports. The
    /// rich per-UPS detail rides `ServiceStatus.detail` (the `ServiceInfo` typed
    /// enum is owned centrally by orca and has no nut variant yet).
    fn status<'a>(
        &'a self,
        _instance: &'a str,
        routes: &'a Routes,
    ) -> BoxFuture<'a, Result<ServiceStatus, ServiceError>> {
        Box::pin(async move {
            let (host, port) = upsd_addr(routes);
            let mut client = NutClient::connect(&host, port)
                .await
                .map_err(ServiceError::Transport)?;
            let upses = client.list_upses().await.map_err(ServiceError::Transport)?;
            let healthy = !upses.is_empty()
                && upses
                    .iter()
                    .all(|u| u.status().is_some() && !u.on_battery());
            let detail = if upses.is_empty() {
                "upsd reachable but reports no UPS".to_string()
            } else {
                upses
                    .iter()
                    .map(|u| {
                        let status = u.status().unwrap_or("?");
                        let charge = u
                            .battery_charge()
                            .map(|c| format!("{c:.0}%"))
                            .unwrap_or_else(|| "?".into());
                        let runtime = u
                            .battery_runtime()
                            .map(|r| format!("{r:.0}s"))
                            .unwrap_or_else(|| "?".into());
                        let voltage = u
                            .input_voltage()
                            .map(|v| format!("{v:.1}V"))
                            .unwrap_or_else(|| "?".into());
                        format!(
                            "{}: {status} (battery {charge}, runtime {runtime}, input {voltage})",
                            u.name
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("; ")
            };
            Ok(ServiceStatus {
                healthy,
                detail,
                ..Default::default()
            })
        })
    }
}

/// Host `upsd` is reached at for this instance: the primary route's host when
/// one is set, else loopback (a netserver monitors its own upsd). Walks the
/// first-class `routes` — the `value` is the bare host, so no URL parsing and no
/// scalar base_url. The `netclient`/`netserver` mode marker (carried in the
/// route value historically) is ignored as a host.
/// `upsd`'s host and the port this instance publishes it on.
fn upsd_addr(routes: &Routes) -> (String, u16) {
    (upsd_host(routes), routes.publish_port(DEFAULT_PORT))
}

fn upsd_host(routes: &Routes) -> String {
    routes
        .enabled()
        .map(|r| r.value.as_str())
        .find(|v| !v.is_empty() && *v != "netclient" && *v != "netserver")
        .map(str::to_string)
        .unwrap_or_else(|| "127.0.0.1".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use plugin_toolkit::service::{Route, Routes};

    #[test]
    fn declares_provider() {
        let b = NutBackend::new("nut");
        assert_eq!(b.provider(), "nut");
        assert_eq!(b.default_port(), 3493);
    }

    #[tokio::test]
    async fn workload_spec_netserver_publishes_port() {
        let b = NutBackend::new("nut");
        let routes = Routes::from(vec![Route::new("lan_v4", "http", "10.0.0.15", None)]);
        let spec = b
            .workload_spec(Runtime::Docker, "rack-ups", &routes)
            .await
            .unwrap();
        assert_eq!(spec.name, "rack-ups");
        assert_eq!(spec.ports, vec!["10.0.0.15:3493:3493".to_string()]);
        assert!(spec.loopback_publish);
        assert!(spec.env.iter().any(|e| e.value == "netserver"));
    }

    #[tokio::test]
    async fn workload_spec_netserver_binds_instance_lan_port() {
        // A second nut instance on the same host binds its own lan_v4 port so it
        // does not collide with the first (3493) — the multi-instance guarantee.
        let b = NutBackend::new("nut");
        let routes = Routes::from(vec![Route::new("lan_v4", "http", "10.0.0.15", Some(3494))]);
        let spec = b
            .workload_spec(Runtime::Docker, "rack-ups-2", &routes)
            .await
            .unwrap();
        assert_eq!(spec.ports, vec!["10.0.0.15:3494:3493".to_string()]);
    }

    #[tokio::test]
    async fn workload_spec_netserver_without_lan_route_is_an_error() {
        let b = NutBackend::new("nut");
        let err = b
            .workload_spec(Runtime::Docker, "rack-ups", &Routes::new())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("nut instance rack-ups"), "{err}");
    }

    #[tokio::test]
    async fn workload_spec_netserver_refuses_loopback_lan_route() {
        let b = NutBackend::new("nut");
        let routes = Routes::from(vec![Route::new("lan_v4", "http", "127.0.0.1", Some(3493))]);
        assert!(b
            .workload_spec(Runtime::Docker, "rack-ups", &routes)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn workload_spec_netclient_publishes_no_port() {
        let b = NutBackend::new("nut");
        let routes = Routes::from(vec![Route::mesh("lan_v4", "netclient", None)]);
        let spec = b
            .workload_spec(Runtime::Lxc, "watcher", &routes)
            .await
            .unwrap();
        assert!(spec.ports.is_empty());
        assert!(!spec.loopback_publish);
        assert!(spec.env.iter().any(|e| e.value == "netclient"));
    }

    #[test]
    fn upsd_addr_uses_the_instance_published_port() {
        let first = Routes::from(vec![Route::new("lan_v4", "http", "10.0.0.15", None)]);
        let second = Routes::from(vec![Route::new("lan_v4", "http", "10.0.0.15", Some(3494))]);
        assert_eq!(upsd_addr(&first), ("10.0.0.15".to_string(), 3493));
        assert_eq!(upsd_addr(&second), ("10.0.0.15".to_string(), 3494));
    }

    #[test]
    fn upsd_host_falls_back_to_loopback() {
        let routes = Routes::new();
        assert_eq!(upsd_host(&routes), "127.0.0.1");
    }

    #[test]
    fn upsd_host_reads_route_host() {
        let routes = Routes::from(vec![Route::new(
            "lan_v4",
            "http",
            "ups-host.example.invalid",
            Some(3493),
        )]);
        assert_eq!(upsd_host(&routes), "ups-host.example.invalid");
    }
}
