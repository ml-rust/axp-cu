# Layer-3 Plugins (`CuPlugin`)

`crates/axp-cu-server` exposes only the 8 app-agnostic core capabilities. Application-specific capabilities live in **Layer 3** as `axp_cu_core::CuPlugin` implementations.

## First-party plugins (`plugins/`)

Official plugins live under `plugins/` and are decoupled from `crates/axp-cu-server`:

- `plugins/office` (`axp-cu-plugin-office`) provides `OfficePlugin`, enabled via `--plugin office` on `axp-cu-server` (built with feature `plugin-office` by default), exposing 4 capabilities:
  - `office_inspect_sheet` and `office_edit_cells` for `.xlsx` workbooks
  - `office_inspect_doc` and `office_edit_doc` for `.docx` documents

## Writing a custom plugin

Implement `axp_cu_core::CuPlugin` (`metadata`, `capabilities`, `invoke`) and register your plugin in a `PluginRegistry`:

```rust
use std::sync::Arc;

use async_trait::async_trait;
use axp_cu_core::{
    CuPlugin, CuResult, PluginCapabilitySpec, PluginMetadata, PluginRegistry, ShellExecutor,
};
use serde_json::{Value, json};

struct MyAppPlugin;

#[async_trait]
impl CuPlugin for MyAppPlugin {
    fn metadata(&self) -> PluginMetadata {
        PluginMetadata {
            name: "my-app".into(),
            version: "0.1.0".into(),
            description: "Custom app automation plugin".into(),
        }
    }

    fn capabilities(&self) -> Vec<PluginCapabilitySpec> {
        vec![PluginCapabilitySpec {
            name: "my_app_ping".into(),
            description: "Run a custom shell check".into(),
            input_schema: json!({ "type": "object", "properties": {} }),
        }]
    }

    async fn invoke(
        &self,
        capability: &str,
        _params: Value,
        shell: &dyn ShellExecutor,
    ) -> CuResult<Value> {
        let res = shell.exec_shell("echo ok").await?;
        Ok(json!({ "capability": capability, "output": res.output.trim() }))
    }
}

fn mount_plugins(registry: &mut PluginRegistry) -> CuResult<()> {
    registry.register(Arc::new(MyAppPlugin))
}
```

## Collision and shadowing rules

`PluginRegistry::register` validates every capability advertised by a plugin:

- Rejects empty or whitespace-only capability names with `CuError::InvalidInput`.
- Rejects duplicate capability names—both within the same plugin and across already-registered plugins—preventing silent shadowing.

## Mounting into an AXP server

Pass your populated `PluginRegistry` to `build_cu_provider_with_plugins_and_cache` when constructing the AXP provider so registered plugin capabilities are advertised in `axp.index` and dispatched through `job.start`.
