use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{CuError, CuResult};
use crate::traits::ShellExecutor;

/// Metadata describing an external Layer-3 [`CuPlugin`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginMetadata {
    pub name: String,
    pub version: String,
    pub description: String,
}

/// Specification for a single capability exposed by a [`CuPlugin`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginCapabilitySpec {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// Layer-3 application plugin trait.
///
/// Plugins extend `axp-cu-server` with domain- or application-specific
/// capabilities without coupling the core platform layer to any specific
/// desktop application.
#[async_trait]
pub trait CuPlugin: Send + Sync {
    /// Returns static metadata identifying this plugin.
    fn metadata(&self) -> PluginMetadata;

    /// Returns the capabilities provided by this plugin.
    fn capabilities(&self) -> Vec<PluginCapabilitySpec>;

    /// Returns `true` if `capability` is read-only (no desktop/document side effects).
    ///
    /// Read-only plugin capabilities execute normally under `--dry-run` and do not
    /// invalidate the desktop media cache. Defaults to `false` (fail-safe).
    fn is_read_only(&self, _capability: &str) -> bool {
        false
    }

    /// Invokes one of this plugin's capabilities using `shell` for execution.
    async fn invoke(
        &self,
        capability: &str,
        params: Value,
        shell: &dyn ShellExecutor,
    ) -> CuResult<Value>;
}

/// Registry of mounted Layer-3 [`CuPlugin`] instances.
#[derive(Default)]
pub struct PluginRegistry {
    plugins: Vec<Arc<dyn CuPlugin>>,
    capability_index: HashMap<String, usize>,
}

impl PluginRegistry {
    /// Creates an empty plugin registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a plugin instance, rejecting empty or duplicate capability names.
    pub fn register(&mut self, plugin: Arc<dyn CuPlugin>) -> CuResult<()> {
        let caps = plugin.capabilities();
        let mut seen_in_plugin = HashSet::with_capacity(caps.len());
        for cap in &caps {
            if cap.name.trim().is_empty() {
                return Err(CuError::InvalidInput(
                    "plugin capability name must not be empty".to_string(),
                ));
            }
            if !seen_in_plugin.insert(cap.name.as_str())
                || self.capability_index.contains_key(&cap.name)
            {
                return Err(CuError::InvalidInput(format!(
                    "duplicate plugin capability: `{}`",
                    cap.name
                )));
            }
        }

        let idx = self.plugins.len();
        for cap in caps {
            self.capability_index.insert(cap.name, idx);
        }
        self.plugins.push(plugin);
        Ok(())
    }

    /// Returns all registered plugins in registration order.
    #[must_use]
    pub fn plugins(&self) -> &[Arc<dyn CuPlugin>] {
        &self.plugins
    }

    /// Collects capability specifications across all registered plugins.
    #[must_use]
    pub fn all_capabilities(&self) -> Vec<PluginCapabilitySpec> {
        self.plugins
            .iter()
            .flat_map(|plugin| plugin.capabilities())
            .collect()
    }

    /// Finds the registered plugin that advertises `capability`.
    #[must_use]
    pub fn find_plugin_for_capability(&self, capability: &str) -> Option<&Arc<dyn CuPlugin>> {
        self.capability_index
            .get(capability)
            .and_then(|&idx| self.plugins.get(idx))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use serde_json::{Value, json};

    use super::{CuPlugin, PluginCapabilitySpec, PluginMetadata, PluginRegistry};
    use crate::error::{CuError, CuResult};
    use crate::traits::{BoxFuture, ShellExecutor};
    use crate::types::ExecResult;

    struct DummyShell;

    impl ShellExecutor for DummyShell {
        fn exec_shell(&self, command: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
            let output = format!("ran:{command}");
            Box::pin(async move {
                Ok(ExecResult {
                    status: "ok".to_string(),
                    returncode: 0,
                    output,
                    error: String::new(),
                })
            })
        }
    }

    struct EchoPlugin;

    #[async_trait]
    impl CuPlugin for EchoPlugin {
        fn metadata(&self) -> PluginMetadata {
            PluginMetadata {
                name: "echo".to_string(),
                version: "0.1.0".to_string(),
                description: "Echo test plugin".to_string(),
            }
        }

        fn capabilities(&self) -> Vec<PluginCapabilitySpec> {
            vec![PluginCapabilitySpec {
                name: "echo_exec".to_string(),
                description: "Run echo command".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "msg": { "type": "string" }
                    },
                    "required": ["msg"]
                }),
            }]
        }

        async fn invoke(
            &self,
            capability: &str,
            params: Value,
            shell: &dyn ShellExecutor,
        ) -> CuResult<Value> {
            if capability != "echo_exec" {
                return Err(CuError::InvalidInput(format!(
                    "unknown capability: {capability}"
                )));
            }
            let msg = params
                .get("msg")
                .and_then(Value::as_str)
                .ok_or_else(|| CuError::InvalidInput("missing `msg`".to_string()))?;
            let res = shell.exec_shell(msg).await?;
            Ok(json!({ "output": res.output }))
        }
    }

    #[test]
    fn registry_registers_and_discovers_capabilities() {
        let mut registry = PluginRegistry::new();
        assert!(registry.plugins().is_empty());
        assert!(registry.all_capabilities().is_empty());
        assert!(registry.find_plugin_for_capability("echo_exec").is_none());

        registry
            .register(Arc::new(EchoPlugin))
            .expect("register echo plugin");
        assert_eq!(registry.plugins().len(), 1);
        assert_eq!(registry.plugins()[0].metadata().name, "echo");

        let caps = registry.all_capabilities();
        assert_eq!(caps.len(), 1);
        assert_eq!(caps[0].name, "echo_exec");

        let found = registry.find_plugin_for_capability("echo_exec");
        assert!(found.is_some());
        assert!(registry.find_plugin_for_capability("missing").is_none());
    }

    #[tokio::test]
    async fn plugin_invoke_uses_shell_executor() {
        let plugin = EchoPlugin;
        let shell = DummyShell;
        let out = plugin
            .invoke("echo_exec", json!({ "msg": "hello" }), &shell)
            .await
            .expect("invoke succeeds");
        assert_eq!(out["output"], "ran:hello");

        let err = plugin
            .invoke("unknown", json!({}), &shell)
            .await
            .expect_err("unknown capability must fail");
        assert!(matches!(err, CuError::InvalidInput(_)));
    }

    struct DuplicateIntraPlugin;

    #[async_trait]
    impl CuPlugin for DuplicateIntraPlugin {
        fn metadata(&self) -> PluginMetadata {
            PluginMetadata {
                name: "dup".to_string(),
                version: "0.1.0".to_string(),
                description: "Duplicate capability test plugin".to_string(),
            }
        }

        fn capabilities(&self) -> Vec<PluginCapabilitySpec> {
            vec![
                PluginCapabilitySpec {
                    name: "dup_cap".to_string(),
                    description: "first".to_string(),
                    input_schema: json!({ "type": "object" }),
                },
                PluginCapabilitySpec {
                    name: "dup_cap".to_string(),
                    description: "second".to_string(),
                    input_schema: json!({ "type": "object" }),
                },
            ]
        }

        async fn invoke(
            &self,
            _capability: &str,
            _params: Value,
            _shell: &dyn ShellExecutor,
        ) -> CuResult<Value> {
            Ok(json!({}))
        }
    }

    struct EmptyCapPlugin;

    #[async_trait]
    impl CuPlugin for EmptyCapPlugin {
        fn metadata(&self) -> PluginMetadata {
            PluginMetadata {
                name: "empty".to_string(),
                version: "0.1.0".to_string(),
                description: "Empty capability name test plugin".to_string(),
            }
        }

        fn capabilities(&self) -> Vec<PluginCapabilitySpec> {
            vec![PluginCapabilitySpec {
                name: "   ".to_string(),
                description: "blank".to_string(),
                input_schema: json!({ "type": "object" }),
            }]
        }

        async fn invoke(
            &self,
            _capability: &str,
            _params: Value,
            _shell: &dyn ShellExecutor,
        ) -> CuResult<Value> {
            Ok(json!({}))
        }
    }

    #[test]
    fn registry_rejects_duplicate_and_empty_capabilities() {
        let mut registry = PluginRegistry::new();
        registry
            .register(Arc::new(EchoPlugin))
            .expect("initial registration succeeds");

        let cross_err = registry
            .register(Arc::new(EchoPlugin))
            .expect_err("duplicate capability across plugins must fail");
        assert!(matches!(cross_err, CuError::InvalidInput(_)));
        assert_eq!(registry.plugins().len(), 1);

        let intra_err = registry
            .register(Arc::new(DuplicateIntraPlugin))
            .expect_err("duplicate capability within plugin must fail");
        assert!(matches!(intra_err, CuError::InvalidInput(_)));
        assert_eq!(registry.plugins().len(), 1);
        assert!(registry.find_plugin_for_capability("dup_cap").is_none());

        let empty_err = registry
            .register(Arc::new(EmptyCapPlugin))
            .expect_err("empty capability name must fail");
        assert!(matches!(empty_err, CuError::InvalidInput(_)));
        assert_eq!(registry.plugins().len(), 1);
    }
}
