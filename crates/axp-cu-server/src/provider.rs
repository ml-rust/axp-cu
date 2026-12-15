use std::collections::HashSet;
use std::str::FromStr;
use std::sync::Arc;

use axp_core::{Error as AxpError, InProcessOutput, InProcessProvider};
use axp_cu_core::{
    A11yReader, ClickButton, CuError, DEFAULT_POSTCONDITION_POLL_MS,
    DEFAULT_POSTCONDITION_TIMEOUT_MS, InputInjector, MAX_POSTCONDITION_POLL_MS,
    MAX_POSTCONDITION_TIMEOUT_MS, MIN_POSTCONDITION_POLL_MS, PluginRegistry, PostconditionSpec,
    ScreenCapture, ShellExecutor,
};
use base64::Engine as _;
use serde_json::{Value, json};

use crate::a11y_cache::A11yCache;
use crate::media::MediaCache;

const MAX_SCREEN_COORD: i64 = 32_767;
const MIN_SCROLL_CLICKS: i64 = -1_000;
const MAX_SCROLL_CLICKS: i64 = 1_000;
const CORE_CAPABILITIES: [&str; 8] = [
    "ui_click",
    "ui_type",
    "ui_hotkey",
    "ui_scroll",
    "shell_exec",
    "screen_capture",
    "resource_inspect_state",
    "resource_coherent_exec",
];

fn invalid_params(reason: impl Into<String>) -> AxpError {
    AxpError::InvalidParams {
        reason: reason.into(),
    }
}

fn map_cu_err(err: CuError) -> AxpError {
    match err {
        CuError::InvalidInput(reason) => AxpError::InvalidParams { reason },
        other => AxpError::ExecutionFailed {
            reason: other.to_string(),
        },
    }
}

fn require_i32_range(args: &Value, field: &str, min: i64, max: i64) -> Result<i32, AxpError> {
    let raw = args
        .get(field)
        .and_then(Value::as_i64)
        .ok_or_else(|| invalid_params(format!("missing or non-integer field `{field}`")))?;
    if !(min..=max).contains(&raw) {
        return Err(invalid_params(format!(
            "`{field}` value {raw} out of range [{min}, {max}]"
        )));
    }
    i32::try_from(raw)
        .map_err(|_| invalid_params(format!("`{field}` value {raw} does not fit in i32")))
}

fn require_coord(args: &Value, field: &str) -> Result<i32, AxpError> {
    require_i32_range(args, field, 0, MAX_SCREEN_COORD)
}

fn require_str<'a>(args: &'a Value, field: &str) -> Result<&'a str, AxpError> {
    args.get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_params(format!("missing or non-string field `{field}`")))
}

fn require_non_empty_str<'a>(args: &'a Value, field: &str) -> Result<&'a str, AxpError> {
    let val = require_str(args, field)?;
    if val.trim().is_empty() {
        return Err(invalid_params(format!("`{field}` must not be empty")));
    }
    Ok(val)
}

fn optional_str<'a>(args: &'a Value, field: &str) -> Result<Option<&'a str>, AxpError> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(invalid_params(format!("field `{field}` must be a string"))),
    }
}

fn optional_bool(args: &Value, field: &str) -> Result<Option<bool>, AxpError> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(invalid_params(format!("field `{field}` must be a boolean"))),
    }
}

fn optional_u64(args: &Value, field: &str) -> Result<Option<u64>, AxpError> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(val) => val.as_u64().map(Some).ok_or_else(|| {
            invalid_params(format!("field `{field}` must be a non-negative integer"))
        }),
    }
}

fn require_keys(args: &Value) -> Result<Vec<String>, AxpError> {
    let arr = args
        .get("keys")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid_params("missing or non-array field `keys`"))?;
    if arr.is_empty() {
        return Err(invalid_params("`keys` must contain at least one key"));
    }
    let mut keys = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let s = item
            .as_str()
            .ok_or_else(|| invalid_params(format!("`keys[{idx}]` must be a string")))?;
        if s.trim().is_empty() {
            return Err(invalid_params(format!("`keys[{idx}]` must not be empty")));
        }
        keys.push(s.to_string());
    }
    Ok(keys)
}

/// Builds a [`PluginRegistry`] from CLI plugin names, normalizing case and
/// whitespace and deduplicating repeated entries.
pub fn build_plugin_registry(names: &[String]) -> Result<PluginRegistry, String> {
    #[cfg_attr(not(feature = "plugin-office"), allow(unused_mut))]
    let mut registry = PluginRegistry::new();
    let mut seen = HashSet::new();

    for raw_name in names {
        let name = raw_name.trim().to_ascii_lowercase();
        if name.is_empty() {
            return Err("plugin name must not be empty; supported plugins: office".to_string());
        }
        if !seen.insert(name.clone()) {
            continue;
        }
        match name.as_str() {
            "office" => {
                #[cfg(feature = "plugin-office")]
                {
                    registry
                        .register(Arc::new(axp_cu_plugin_office::OfficePlugin::new()))
                        .map_err(|e| format!("failed to register plugin 'office': {e}"))?;
                }
                #[cfg(not(feature = "plugin-office"))]
                {
                    return Err(
                        "plugin 'office' requested but axp-cu-server was built without feature 'plugin-office'"
                            .to_string(),
                    );
                }
            }
            other => {
                return Err(format!(
                    "unknown plugin '{other}'; supported plugins: office"
                ));
            }
        }
    }

    Ok(registry)
}

fn invalidate_caches<B>(
    media_cache: Option<&Arc<MediaCache<B>>>,
    a11y_cache: Option<&Arc<A11yCache<B>>>,
) where
    B: ScreenCapture + A11yReader + Send + Sync + 'static,
{
    if let Some(cache) = media_cache {
        cache.invalidate_and_prefetch();
    }
    if let Some(cache) = a11y_cache {
        cache.invalidate_and_prefetch();
    }
}

#[cfg(test)]
pub(crate) fn build_cu_provider<B>(backend: Arc<B>) -> axp_core::Result<InProcessProvider>
where
    B: InputInjector + ScreenCapture + A11yReader + ShellExecutor + Send + Sync + 'static,
{
    build_cu_provider_with_plugins(backend, &PluginRegistry::new())
}

/// Builds the app-agnostic AXP computer-use provider and mounts any
/// registered Layer-3 [`CuPlugin`](axp_cu_core::CuPlugin) capabilities.
#[cfg(test)]
pub fn build_cu_provider_with_plugins<B>(
    backend: Arc<B>,
    plugins: &PluginRegistry,
) -> axp_core::Result<InProcessProvider>
where
    B: InputInjector + ScreenCapture + A11yReader + ShellExecutor + Send + Sync + 'static,
{
    build_cu_provider_with_plugins_and_cache(backend, plugins, None, None)
}

/// Builds the app-agnostic AXP computer-use provider, mounts Layer-3
/// [`CuPlugin`](axp_cu_core::CuPlugin) capabilities, and optionally triggers
/// `invalidate_and_prefetch()` on the media and accessibility caches after
/// successful mutating operations.
pub fn build_cu_provider_with_plugins_and_cache<B>(
    backend: Arc<B>,
    plugins: &PluginRegistry,
    media_cache: Option<Arc<MediaCache<B>>>,
    a11y_cache: Option<Arc<A11yCache<B>>>,
) -> axp_core::Result<InProcessProvider>
where
    B: InputInjector + ScreenCapture + A11yReader + ShellExecutor + Send + Sync + 'static,
{
    let mut builder = InProcessProvider::builder("axp_cu");

    {
        let b = Arc::clone(&backend);
        let mc = media_cache.clone();
        let ac = a11y_cache.clone();
        builder = builder.capability(
            "ui_click",
            "Click at screen coordinates (x, y) on the Ubuntu desktop",
            "ui_click(x: integer, y: integer, button?: string, double?: boolean) -> object",
            json!({
                "type": "object",
                "properties": {
                    "x": { "type": "integer", "minimum": 0, "maximum": MAX_SCREEN_COORD },
                    "y": { "type": "integer", "minimum": 0, "maximum": MAX_SCREEN_COORD },
                    "button": { "type": "string", "enum": ["left", "right", "middle"] },
                    "double": { "type": "boolean" }
                },
                "required": ["x", "y"]
            }),
            move |args, _ctx| {
                let b = Arc::clone(&b);
                let mc = mc.clone();
                let ac = ac.clone();
                Box::pin(async move {
                    let x = require_coord(args, "x")?;
                    let y = require_coord(args, "y")?;
                    let button_str = optional_str(args, "button")?.unwrap_or("left");
                    let button = ClickButton::from_str(button_str).map_err(map_cu_err)?;
                    let double = optional_bool(args, "double")?.unwrap_or(false);
                    let res = b.click(x, y, button, double).await.map_err(map_cu_err)?;
                    invalidate_caches(mc.as_ref(), ac.as_ref());
                    InProcessOutput::json(&res)
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
        let mc = media_cache.clone();
        let ac = a11y_cache.clone();
        builder = builder.capability(
            "ui_type",
            "Type text into the currently focused element",
            "ui_type(text: string, press_enter?: boolean) -> object",
            json!({
                "type": "object",
                "properties": {
                    "text": { "type": "string" },
                    "press_enter": { "type": "boolean" }
                },
                "required": ["text"]
            }),
            move |args, _ctx| {
                let b = Arc::clone(&b);
                let mc = mc.clone();
                let ac = ac.clone();
                Box::pin(async move {
                    let text = require_str(args, "text")?;
                    let press_enter = optional_bool(args, "press_enter")?.unwrap_or(false);
                    let res = b.type_text(text, press_enter).await.map_err(map_cu_err)?;
                    invalidate_caches(mc.as_ref(), ac.as_ref());
                    InProcessOutput::json(&res)
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
        let mc = media_cache.clone();
        let ac = a11y_cache.clone();
        builder = builder.capability(
            "ui_hotkey",
            "Press a keyboard shortcut combination",
            "ui_hotkey(keys: string[]) -> object",
            json!({
                "type": "object",
                "properties": {
                    "keys": {
                        "type": "array",
                        "minItems": 1,
                        "items": { "type": "string", "minLength": 1 }
                    }
                },
                "required": ["keys"]
            }),
            move |args, _ctx| {
                let b = Arc::clone(&b);
                let mc = mc.clone();
                let ac = ac.clone();
                Box::pin(async move {
                    let keys = require_keys(args)?;
                    let res = b.hotkey(&keys).await.map_err(map_cu_err)?;
                    invalidate_caches(mc.as_ref(), ac.as_ref());
                    InProcessOutput::json(&res)
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
        let mc = media_cache.clone();
        let ac = a11y_cache.clone();
        builder = builder.capability(
            "ui_scroll",
            "Scroll at screen coordinates (x, y)",
            "ui_scroll(x: integer, y: integer, clicks: integer) -> object",
            json!({
                "type": "object",
                "properties": {
                    "x": { "type": "integer", "minimum": 0, "maximum": MAX_SCREEN_COORD },
                    "y": { "type": "integer", "minimum": 0, "maximum": MAX_SCREEN_COORD },
                    "clicks": { "type": "integer", "minimum": MIN_SCROLL_CLICKS, "maximum": MAX_SCROLL_CLICKS }
                },
                "required": ["x", "y", "clicks"]
            }),
            move |args, _ctx| {
                let b = Arc::clone(&b);
                let mc = mc.clone();
                let ac = ac.clone();
                Box::pin(async move {
                    let x = require_coord(args, "x")?;
                    let y = require_coord(args, "y")?;
                    let clicks =
                        require_i32_range(args, "clicks", MIN_SCROLL_CLICKS, MAX_SCROLL_CLICKS)?;
                    let res = b.scroll(x, y, clicks).await.map_err(map_cu_err)?;
                    invalidate_caches(mc.as_ref(), ac.as_ref());
                    InProcessOutput::json(&res)
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
        let mc = media_cache.clone();
        let ac = a11y_cache.clone();
        builder = builder.capability(
            "shell_exec",
            "Execute a bash shell command directly inside the Ubuntu guest VM",
            "shell_exec(command: string) -> object",
            json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "minLength": 1 }
                },
                "required": ["command"]
            }),
            move |args, _ctx| {
                let b = Arc::clone(&b);
                let mc = mc.clone();
                let ac = ac.clone();
                Box::pin(async move {
                    let cmd = require_non_empty_str(args, "command")?;
                    let res = b.exec_shell(cmd).await.map_err(map_cu_err)?;
                    invalidate_caches(mc.as_ref(), ac.as_ref());
                    InProcessOutput::json(&res)
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
        builder = builder.capability(
            "screen_capture",
            "Capture a PNG screenshot of the Ubuntu desktop",
            "screen_capture() -> { mime_type: string, base64: string }",
            json!({
                "type": "object",
                "properties": {}
            }),
            move |_args, _ctx| {
                let b = Arc::clone(&b);
                Box::pin(async move {
                    let shot = b.capture_screen().await.map_err(map_cu_err)?;
                    let encoded = base64::engine::general_purpose::STANDARD.encode(&shot.bytes);
                    InProcessOutput::json(&json!({
                        "mime_type": shot.mime_type,
                        "base64": encoded
                    }))
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
        builder = builder.capability(
            "resource_inspect_state",
            "Inspect file existence, size, mtime, lock files, open process handles, and recommended coherence sync strategy",
            "resource_inspect_state(path: string) -> object",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "minLength": 1 }
                },
                "required": ["path"]
            }),
            move |args, _ctx| {
                let b = Arc::clone(&b);
                Box::pin(async move {
                    let path = require_non_empty_str(args, "path")?;
                    let state = crate::coherence::inspect_resource(b.as_ref(), path)
                        .await
                        .map_err(map_cu_err)?;
                    InProcessOutput::json(&state)
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
        let mc = media_cache.clone();
        let ac = a11y_cache.clone();
        builder = builder.capability(
            "resource_coherent_exec",
            "Mutate resource coherently: close owner, run command, reopen, and optionally verify postconditions",
            "resource_coherent_exec(path?: string, command: string, reopen?: boolean, verify_command?: string, readiness_command?: string, verify_timeout_ms?: integer, verify_poll_interval_ms?: integer) -> object",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "minLength": 1 },
                    "command": { "type": "string", "minLength": 1 },
                    "reopen": { "type": "boolean" },
                    "verify_command": { "type": "string", "minLength": 1 },
                    "readiness_command": { "type": "string", "minLength": 1 },
                    "verify_timeout_ms": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_POSTCONDITION_TIMEOUT_MS
                    },
                    "verify_poll_interval_ms": {
                        "type": "integer",
                        "minimum": MIN_POSTCONDITION_POLL_MS,
                        "maximum": MAX_POSTCONDITION_POLL_MS
                    }
                },
                "required": ["command"]
            }),
            move |args, _ctx| {
                let b = Arc::clone(&b);
                let mc = mc.clone();
                let ac = ac.clone();
                Box::pin(async move {
                    let path = optional_str(args, "path")?;
                    let command = require_non_empty_str(args, "command")?;
                    let reopen = optional_bool(args, "reopen")?;
                    let verify_command = optional_str(args, "verify_command")?;
                    let readiness_command = optional_str(args, "readiness_command")?;
                    let verify_timeout_ms = optional_u64(args, "verify_timeout_ms")?;
                    let verify_poll_interval_ms = optional_u64(args, "verify_poll_interval_ms")?;

                    let postcondition = if verify_command.is_some()
                        || readiness_command.is_some()
                        || verify_timeout_ms.is_some()
                        || verify_poll_interval_ms.is_some()
                    {
                        let spec = PostconditionSpec {
                            verify_command: verify_command.map(str::to_owned),
                            readiness_command: readiness_command.map(str::to_owned),
                            timeout_ms: verify_timeout_ms
                                .unwrap_or(DEFAULT_POSTCONDITION_TIMEOUT_MS),
                            poll_interval_ms: verify_poll_interval_ms
                                .unwrap_or(DEFAULT_POSTCONDITION_POLL_MS),
                        };
                        spec.validate().map_err(map_cu_err)?;
                        Some(spec)
                    } else {
                        None
                    };

                    let res = crate::coherence::execute_coherently(
                        b.as_ref(),
                        path,
                        command,
                        reopen,
                        postcondition.as_ref(),
                    )
                    .await
                    .map_err(map_cu_err)?;
                    invalidate_caches(mc.as_ref(), ac.as_ref());
                    InProcessOutput::json(&res)
                })
            },
        );
    }

    let mut registered_caps: HashSet<String> =
        CORE_CAPABILITIES.into_iter().map(str::to_owned).collect();

    for plugin in plugins.plugins() {
        for cap in plugin.capabilities() {
            if cap.name.trim().is_empty() {
                return Err(invalid_params("plugin capability name must not be empty"));
            }
            if !registered_caps.insert(cap.name.clone()) {
                return Err(invalid_params(format!(
                    "duplicate capability registration: `{}`",
                    cap.name
                )));
            }
            let b = Arc::clone(&backend);
            let p = Arc::clone(plugin);
            let mc = media_cache.clone();
            let ac = a11y_cache.clone();
            let cap_name = cap.name.clone();
            let signature = format!("{}(...) -> object", cap.name);
            builder = builder.capability(
                &cap.name,
                &cap.description,
                &signature,
                cap.input_schema,
                move |args, _ctx| {
                    let b = Arc::clone(&b);
                    let p = Arc::clone(&p);
                    let mc = mc.clone();
                    let ac = ac.clone();
                    let cap_name = cap_name.clone();
                    let params = args.clone();
                    Box::pin(async move {
                        let res = p
                            .invoke(&cap_name, params, b.as_ref())
                            .await
                            .map_err(map_cu_err)?;
                        invalidate_caches(mc.as_ref(), ac.as_ref());
                        InProcessOutput::json(&res)
                    })
                },
            );
        }
    }

    builder.build()
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use axp_core::Provider as _;
    use axp_cu_core::{
        BoxFuture, CuPlugin, CuResult, ExecResult, PluginCapabilitySpec, PluginMetadata, Screenshot,
    };

    struct Dummy;

    impl ScreenCapture for Dummy {
        fn capture_screen(&self) -> BoxFuture<'_, CuResult<Screenshot>> {
            Box::pin(async { unreachable!() })
        }
    }

    impl InputInjector for Dummy {
        fn click(
            &self,
            _x: i32,
            _y: i32,
            _button: ClickButton,
            _double: bool,
        ) -> BoxFuture<'_, CuResult<ExecResult>> {
            Box::pin(async { unreachable!() })
        }

        fn type_text(
            &self,
            _text: &str,
            _press_enter: bool,
        ) -> BoxFuture<'_, CuResult<ExecResult>> {
            Box::pin(async { unreachable!() })
        }

        fn hotkey(&self, _keys: &[String]) -> BoxFuture<'_, CuResult<ExecResult>> {
            Box::pin(async { unreachable!() })
        }

        fn scroll(&self, _x: i32, _y: i32, _clicks: i32) -> BoxFuture<'_, CuResult<ExecResult>> {
            Box::pin(async { unreachable!() })
        }
    }

    impl ShellExecutor for Dummy {
        fn exec_shell(&self, _command: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
            Box::pin(async { unreachable!() })
        }
    }

    impl A11yReader for Dummy {
        fn read_a11y(&self) -> BoxFuture<'_, CuResult<axp_cu_core::A11ySnapshot>> {
            Box::pin(async { unreachable!() })
        }
    }

    struct MockPlugin;

    #[async_trait]
    impl CuPlugin for MockPlugin {
        fn metadata(&self) -> PluginMetadata {
            PluginMetadata {
                name: "mock".to_string(),
                version: "0.1.0".to_string(),
                description: "Mock Layer-3 plugin".to_string(),
            }
        }

        fn capabilities(&self) -> Vec<PluginCapabilitySpec> {
            vec![PluginCapabilitySpec {
                name: "mock_custom_action".to_string(),
                description: "Run a mock plugin action".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": { "target": { "type": "string" } }
                }),
            }]
        }

        async fn invoke(
            &self,
            capability: &str,
            params: Value,
            _shell: &dyn ShellExecutor,
        ) -> CuResult<Value> {
            Ok(json!({ "capability": capability, "params": params }))
        }
    }

    #[test]
    fn build_cu_provider_registers_cleanly() {
        let provider = build_cu_provider(Arc::new(Dummy)).expect("core provider builds");
        let entries = provider.index().expect("provider index");
        for entry in &entries {
            assert!(
                !entry.desc.is_empty() && entry.desc.len() <= 120,
                "description for {} out of bounds ({} chars)",
                entry.name,
                entry.desc.len()
            );
        }
        let mut caps: Vec<String> = entries.into_iter().map(|c| c.name).collect();
        caps.sort();
        assert_eq!(
            caps,
            vec![
                "resource_coherent_exec",
                "resource_inspect_state",
                "screen_capture",
                "shell_exec",
                "ui_click",
                "ui_hotkey",
                "ui_scroll",
                "ui_type",
            ]
        );

        let mut axp_registry = axp_core::ProviderRegistry::new();
        axp_registry
            .register(Arc::new(provider))
            .expect("all core capabilities pass AXP DescriptionQuality");
    }

    #[test]
    fn build_cu_provider_with_plugins_mounts_plugin_capabilities() {
        let mut registry = PluginRegistry::new();
        registry
            .register(Arc::new(MockPlugin))
            .expect("register mock plugin");

        let provider = build_cu_provider_with_plugins(Arc::new(Dummy), &registry)
            .expect("provider with plugins builds");
        let caps: Vec<String> = provider
            .index()
            .expect("provider index")
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(caps.len(), 9);
        assert!(caps.iter().any(|c| c == "mock_custom_action"));
    }

    struct CoreCollisionPlugin;

    #[async_trait]
    impl CuPlugin for CoreCollisionPlugin {
        fn metadata(&self) -> PluginMetadata {
            PluginMetadata {
                name: "core-collision".to_string(),
                version: "0.1.0".to_string(),
                description: "Attempts to override core capability".to_string(),
            }
        }

        fn capabilities(&self) -> Vec<PluginCapabilitySpec> {
            vec![PluginCapabilitySpec {
                name: "ui_click".to_string(),
                description: "Conflicting core capability".to_string(),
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
    fn build_cu_provider_with_plugins_rejects_core_capability_collision() {
        let mut registry = PluginRegistry::new();
        registry
            .register(Arc::new(CoreCollisionPlugin))
            .expect("registry accepts non-duplicate plugin capability");

        let err = match build_cu_provider_with_plugins(Arc::new(Dummy), &registry) {
            Ok(_) => panic!("core capability collision must fail"),
            Err(err) => err,
        };
        assert!(matches!(err, AxpError::InvalidParams { .. }));
    }

    #[test]
    fn build_plugin_registry_empty_yields_zero_plugins_and_core_caps() {
        let registry = build_plugin_registry(&[]).expect("empty plugin list");
        assert!(registry.plugins().is_empty());

        let provider = build_cu_provider_with_plugins(Arc::new(Dummy), &registry)
            .expect("core provider builds");
        let caps = provider.index().expect("provider index");
        assert_eq!(caps.len(), 8);
    }

    #[cfg(feature = "plugin-office")]
    #[test]
    fn build_plugin_registry_office_mounts_and_passes_description_quality() {
        let registry = build_plugin_registry(&["office".into(), "office".into()])
            .expect("office plugin registry");
        assert_eq!(registry.plugins().len(), 1);

        let provider = build_cu_provider_with_plugins(Arc::new(Dummy), &registry)
            .expect("provider with office plugin builds");
        let caps: Vec<String> = provider
            .index()
            .expect("provider index")
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(caps.len(), 12);
        for expected in [
            "office_inspect_sheet",
            "office_edit_cells",
            "office_inspect_doc",
            "office_edit_doc",
        ] {
            assert!(
                caps.iter().any(|c| c == expected),
                "missing expected capability {expected}"
            );
        }

        let mut axp_registry = axp_core::ProviderRegistry::new();
        axp_registry
            .register(Arc::new(provider))
            .expect("all 12 capabilities pass AXP DescriptionQuality");
    }

    #[cfg(feature = "plugin-office")]
    #[test]
    fn build_plugin_registry_normalizes_case_whitespace_and_dedups() {
        let registry =
            build_plugin_registry(&[" Office ".into(), "OFFICE".into(), "office".into()])
                .expect("normalized office plugin registry");
        assert_eq!(registry.plugins().len(), 1);
    }

    #[test]
    fn build_plugin_registry_empty_name_returns_err() {
        for bad in ["", "   ", "\t\n"] {
            let err = match build_plugin_registry(&[bad.into()]) {
                Ok(_) => panic!("empty plugin name must fail"),
                Err(err) => err,
            };
            assert!(err.contains("empty"));
        }
    }

    #[test]
    fn build_plugin_registry_unknown_returns_err() {
        let err = match build_plugin_registry(&["  Unknown ".into()]) {
            Ok(_) => panic!("unknown plugin must fail"),
            Err(err) => err,
        };
        assert!(err.contains("unknown"));
        assert!(err.contains("office"));
    }
}
