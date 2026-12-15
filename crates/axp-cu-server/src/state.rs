use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use axp_core::StateProvider;
use axp_cu_core::A11yReader;
use axp_proto::{StateEntry, StateSummary};
use serde_json::json;

const A11Y_URI: &str = "desktop://a11y";

pub(crate) struct DesktopA11yProvider<B: A11yReader + Send + Sync + 'static> {
    backend: Arc<B>,
    revision: AtomicU64,
}

impl<B: A11yReader + Send + Sync + 'static> DesktopA11yProvider<B> {
    pub(crate) fn new(backend: Arc<B>) -> Self {
        Self {
            backend,
            revision: AtomicU64::new(1),
        }
    }
}

impl<B: A11yReader + Send + Sync + 'static> StateProvider for DesktopA11yProvider<B> {
    fn list(&self, prefix: Option<&str>) -> Vec<StateSummary> {
        if prefix.is_some_and(|p| !A11Y_URI.starts_with(p)) {
            return Vec::new();
        }
        vec![StateSummary {
            uri: A11Y_URI.to_string(),
            content_type: "application/json".to_string(),
            revision: self.revision.load(Ordering::Relaxed),
        }]
    }

    fn read(&self, uri: &str) -> Option<StateEntry> {
        if uri != A11Y_URI {
            return None;
        }
        let rev = self.revision.fetch_add(1, Ordering::Relaxed) + 1;
        let backend = Arc::clone(&self.backend);
        let read_fut = async move {
            match backend.read_a11y().await {
                Ok(snap) => serde_json::to_value(&snap)
                    .unwrap_or_else(|e| json!({ "error": e.to_string(), "nodes": [] })),
                Err(err) => json!({ "error": err.to_string(), "nodes": [] }),
            }
        };

        let value = match tokio::runtime::Handle::try_current() {
            Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(|| handle.block_on(read_fut))
            }
            _ => std::thread::spawn(move || {
                match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt.block_on(read_fut),
                    Err(err) => json!({ "error": err.to_string(), "nodes": [] }),
                }
            })
            .join()
            .unwrap_or_else(|_| json!({ "error": "a11y reader thread panicked", "nodes": [] })),
        };

        Some(StateEntry {
            uri: A11Y_URI.to_string(),
            content_type: "application/json".to_string(),
            revision: rev,
            value,
        })
    }
}
