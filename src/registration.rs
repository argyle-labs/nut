
use plugin_toolkit::anyhow::Result;
use plugin_toolkit::contract::diagnostics::{
    DiagnoseArgs, DiagnosticsProvider, Finding, FindingKind,
};
use plugin_toolkit::contract::ups::{
    UpsConfig, UpsConfigOutcome, UpsProvider, UpsQueryArgs, UpsState,
};
use plugin_toolkit::contract::BoxFuture;

pub struct NutDiagnostics {
    pub upsd_host: String,
}

impl DiagnosticsProvider for NutDiagnostics {
    fn name(&self) -> &str {
        crate::PROVIDER
    }

    fn diagnose(&self, args: DiagnoseArgs) -> BoxFuture<'_, Result<Vec<Finding>>> {
        Box::pin(async move { Ok(crate::checks::diagnose_typed(args, &self.upsd_host).await) })
    }

    fn kinds(&self) -> Vec<FindingKind> {
        crate::checks::KINDS.iter().map(|k| (*k).into()).collect()
    }
}

pub struct NutUps {
    pub upsd_host: String,
}

impl UpsProvider for NutUps {
    fn name(&self) -> &str {
        crate::PROVIDER
    }

    fn state(&self, args: UpsQueryArgs) -> BoxFuture<'_, Result<Vec<UpsState>>> {
        Box::pin(async move {
            crate::ups::state_typed(args, &self.upsd_host)
                .await
                .map_err(|e| plugin_toolkit::anyhow::anyhow!(e))
        })
    }

    fn config_get(&self, args: UpsQueryArgs) -> BoxFuture<'_, Result<Vec<UpsConfig>>> {
        Box::pin(async move {
            crate::ups::config_get_typed(args).map_err(|e| plugin_toolkit::anyhow::anyhow!(e))
        })
    }

    fn config_set(&self, config: UpsConfig) -> BoxFuture<'_, Result<UpsConfigOutcome>> {
        Box::pin(async move { Ok(crate::ups::config_set_typed(config)) })
    }
}
