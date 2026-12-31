//! Guards against drift between the Helm chart (`deploy/helm/mcportal`) and `src/config.rs`.
//!
//! The chart passes the registry through without validating it, so the gateway's own loader is
//! what must accept the rendered file. Ignored by default because it needs a registry rendered
//! by Helm; `.github/workflows/chart.yml` runs it on every set of values:
//!
//! ```bash
//! MCPORTAL_RENDERED_REGISTRY=/path/to/registry.yaml \
//!   cargo test --test chart_registry -- --ignored
//! ```

use std::path::PathBuf;

use mcportal::config::Config;

#[test]
#[ignore = "requires MCPORTAL_RENDERED_REGISTRY"]
fn rendered_registry_is_accepted() {
    let path = std::env::var_os("MCPORTAL_RENDERED_REGISTRY")
        .map(PathBuf::from)
        .expect("MCPORTAL_RENDERED_REGISTRY must point to a registry rendered by the chart");
    let config = Config::load(&path).expect("the gateway must accept the rendered registry");
    // Any other address would make the pod unreachable for the Service and the probes.
    assert_eq!(config.gateway.http.bind, "0.0.0.0:8000");
}
