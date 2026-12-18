pub mod input;
pub mod output;

use std::sync::Arc;
use std::time::Duration;

use grafton_ndi::{Finder, FinderOptions, Ndi};
use tracing::{info, warn};

/// Attempts to initialize the NDI 6 runtime dynamically.
/// Returns `None` (without panicking) if `libndi.so.6` / `Processing.NDI.Lib.x64.dll`
/// is not installed on the machine.
pub fn init_ndi() -> Option<Arc<Ndi>> {
    match Ndi::new() {
        Ok(ndi) => {
            info!("NDI runtime initialized successfully");
            Some(Arc::new(ndi))
        }
        Err(err) => {
            warn!(
                "NDI runtime unavailable ({err}). Install NDI 6 Runtime (or set NDI_RUNTIME_DIR_V6) to enable NDI I/O."
            );
            None
        }
    }
}

/// Runs a short `Finder` scan on the local subnet and returns discovered NDI source names.
pub fn discover_sources(ndi: &Ndi, timeout: Duration) -> Vec<String> {
    let options = FinderOptions::new().show_local_sources(true);
    let finder = match Finder::new(ndi, &options) {
        Ok(f) => f,
        Err(err) => {
            warn!("Failed to create NDI Finder: {err}");
            return Vec::new();
        }
    };

    match finder.find_sources(timeout) {
        Ok(sources) => sources.into_iter().map(|s| s.name().to_string()).collect(),
        Err(err) => {
            warn!("NDI source discovery failed: {err}");
            Vec::new()
        }
    }
}
