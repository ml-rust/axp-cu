use async_trait::async_trait;
use axp_cu_core::{
    CuError, CuPlugin, CuResult, PluginCapabilitySpec, PluginMetadata, ShellExecutor,
};
use serde_json::{Value, json};

use crate::docx::{edit_doc, inspect_doc, parse_doc_edits};
use crate::pptx::{edit_slides, inspect_slides, parse_slide_edits};
use crate::xlsx::{
    edit_cells, inspect_sheet, optional_bool, optional_str, optional_usize_range, parse_cell_edits,
    require_non_empty_str,
};

/// Optional Office (`.xlsx`, `.docx`, `.pptx`) plugin implementing [`CuPlugin`].
pub struct OfficePlugin;

impl OfficePlugin {
    /// Creates a new [`OfficePlugin`] instance.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl Default for OfficePlugin {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl CuPlugin for OfficePlugin {
    fn metadata(&self) -> PluginMetadata {
        PluginMetadata {
            name: "office".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            description: "Optional Office (.xlsx, .docx, .pptx) inspection and coherent editing"
                .to_string(),
        }
    }

    fn is_read_only(&self, capability: &str) -> bool {
        matches!(
            capability,
            "office_inspect_sheet" | "office_inspect_doc" | "office_inspect_slides"
        )
    }

    fn capabilities(&self) -> Vec<PluginCapabilitySpec> {
        vec![
            PluginCapabilitySpec {
                name: "office_inspect_sheet".to_string(),
                description: "Inspect sheets, rows, cell values, formulas, and lock state of an .xlsx file".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "minLength": 1 },
                        "sheet": { "type": "string", "minLength": 1 },
                        "start_row": { "type": "integer", "minimum": 1 },
                        "max_rows": { "type": "integer", "minimum": 1, "maximum": 200 }
                    },
                    "required": ["path"]
                }),
            },
            PluginCapabilitySpec {
                name: "office_edit_cells".to_string(),
                description: "Edit cells in an .xlsx file coherently (edits: [{\"cell\":\"B3\",\"value\":\"x\"}] or {\"B3\":\"x\"})".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "minLength": 1 },
                        "sheet": { "type": "string", "minLength": 1 },
                        "edits": {
                            "oneOf": [
                                {
                                    "type": "array",
                                    "minItems": 1,
                                    "items": {
                                        "type": "object",
                                        "properties": {
                                            "cell": { "type": "string", "minLength": 2 },
                                            "value": { "type": ["string", "number", "boolean"] },
                                            "formula": { "type": "string", "minLength": 1 }
                                        },
                                        "required": ["cell"]
                                    }
                                },
                                {
                                    "type": "object",
                                    "minProperties": 1
                                }
                            ]
                        },
                        "reopen": { "type": "boolean" }
                    },
                    "required": ["path", "edits"]
                }),
            },
            PluginCapabilitySpec {
                name: "office_inspect_doc".to_string(),
                description: "Inspect paragraphs, headings, tables, and lock state of a .docx file".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "minLength": 1 },
                        "start_block": { "type": "integer", "minimum": 1 },
                        "max_blocks": { "type": "integer", "minimum": 1, "maximum": 200 },
                        "include_tables": { "type": "boolean" }
                    },
                    "required": ["path"]
                }),
            },
            PluginCapabilitySpec {
                name: "office_edit_doc".to_string(),
                description: "Edit .docx paragraphs, text, and table cells coherently via atomic zip rewrite".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "minLength": 1 },
                        "edits": {
                            "type": "array",
                            "minItems": 1,
                            "items": {
                                "type": "object",
                                "properties": {
                                    "op": {
                                        "type": "string",
                                        "enum": [
                                            "replace_text",
                                            "set_paragraph",
                                            "insert_paragraph",
                                            "delete_paragraph",
                                            "set_table_cell"
                                        ]
                                    },
                                    "find": { "type": "string", "minLength": 1 },
                                    "replace": { "type": "string" },
                                    "count": { "type": "integer", "minimum": 1 },
                                    "paragraph_index": { "type": "integer", "minimum": 0 },
                                    "text": { "type": "string" },
                                    "style": { "type": "string", "minLength": 1 },
                                    "table_index": { "type": "integer", "minimum": 0 },
                                    "row": { "type": "integer", "minimum": 0 },
                                    "col": { "type": "integer", "minimum": 0 }
                                },
                                "required": ["op"]
                            }
                        },
                        "reopen": { "type": "boolean" }
                    },
                    "required": ["path", "edits"]
                }),
            },
            PluginCapabilitySpec {
                name: "office_inspect_slides".to_string(),
                description: "Inspect slides, shapes, paragraphs, and font styling of a .pptx file".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "minLength": 1 },
                        "slide_start": { "type": "integer", "minimum": 1 },
                        "slide_limit": { "type": "integer", "minimum": 1, "maximum": 200 }
                    },
                    "required": ["path"]
                }),
            },
            PluginCapabilitySpec {
                name: "office_edit_slides".to_string(),
                description: "Edit .pptx slide text, font color, font name, size, and bold via atomic zip rewrite".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "minLength": 1 },
                        "edits": {
                            "type": "array",
                            "minItems": 1,
                            "items": {
                                "type": "object",
                                "properties": {
                                    "slide": {
                                        "oneOf": [
                                            { "type": "integer", "minimum": 1 },
                                            { "type": "string", "enum": ["all"] }
                                        ]
                                    },
                                    "shape_index": { "type": "integer", "minimum": 0 },
                                    "text": { "type": "string" },
                                    "font_color": { "type": "string", "minLength": 6, "maxLength": 7 },
                                    "font_name": { "type": "string", "minLength": 1 },
                                    "font_size_pt": { "type": "number", "exclusiveMinimum": 0 },
                                    "bold": { "type": "boolean" }
                                },
                                "required": ["slide"]
                            }
                        },
                        "reopen": { "type": "boolean" }
                    },
                    "required": ["path", "edits"]
                }),
            },
        ]
    }

    async fn invoke(
        &self,
        capability: &str,
        params: Value,
        shell: &dyn ShellExecutor,
    ) -> CuResult<Value> {
        match capability {
            "office_inspect_sheet" => {
                let path = require_non_empty_str(&params, "path")?;
                let sheet = optional_str(&params, "sheet")?.filter(|s| !s.trim().is_empty());
                let start_row = optional_usize_range(&params, "start_row", 1, usize::MAX, 1)?;
                let max_rows = optional_usize_range(&params, "max_rows", 1, 200, 60)?;
                inspect_sheet(shell, path, sheet, start_row, max_rows).await
            }
            "office_edit_cells" => {
                let path = require_non_empty_str(&params, "path")?;
                let sheet = optional_str(&params, "sheet")?.filter(|s| !s.trim().is_empty());
                let reopen = optional_bool(&params, "reopen")?;
                let edits_val = params
                    .get("edits")
                    .ok_or_else(|| CuError::InvalidInput("missing field `edits`".to_string()))?;
                let edits = parse_cell_edits(edits_val)?;
                edit_cells(shell, path, sheet, &edits, reopen).await
            }
            "office_inspect_doc" => {
                let path = require_non_empty_str(&params, "path")?;
                let start_block = optional_usize_range(&params, "start_block", 1, usize::MAX, 1)?;
                let max_blocks = optional_usize_range(&params, "max_blocks", 1, 200, 60)?;
                let include_tables = optional_bool(&params, "include_tables")?.unwrap_or(true);
                inspect_doc(shell, path, start_block, max_blocks, include_tables).await
            }
            "office_edit_doc" => {
                let path = require_non_empty_str(&params, "path")?;
                let reopen = optional_bool(&params, "reopen")?;
                let edits_val = params
                    .get("edits")
                    .ok_or_else(|| CuError::InvalidInput("missing field `edits`".to_string()))?;
                let edits = parse_doc_edits(edits_val)?;
                edit_doc(shell, path, &edits, reopen).await
            }
            "office_inspect_slides" => {
                let path = require_non_empty_str(&params, "path")?;
                let slide_start = optional_usize_range(&params, "slide_start", 1, usize::MAX, 1)?;
                let slide_limit = optional_usize_range(&params, "slide_limit", 1, 200, 20)?;
                inspect_slides(shell, path, slide_start, slide_limit).await
            }
            "office_edit_slides" => {
                let path = require_non_empty_str(&params, "path")?;
                let reopen = optional_bool(&params, "reopen")?;
                let edits_val = params
                    .get("edits")
                    .ok_or_else(|| CuError::InvalidInput("missing field `edits`".to_string()))?;
                let edits = parse_slide_edits(edits_val)?;
                edit_slides(shell, path, &edits, reopen).await
            }
            _ => Err(CuError::InvalidInput(format!(
                "unknown office plugin capability: {capability}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use axp_cu_core::{BoxFuture, CuError, CuPlugin, CuResult, ExecResult, ShellExecutor};
    use serde_json::json;

    use super::OfficePlugin;

    struct DummyShell;

    impl ShellExecutor for DummyShell {
        fn exec_shell(&self, _command: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
            Box::pin(async {
                Ok(ExecResult {
                    status: "ok".to_string(),
                    returncode: 0,
                    output: "{}".to_string(),
                    error: String::new(),
                })
            })
        }
    }

    #[tokio::test]
    async fn office_plugin_metadata_capabilities_and_dispatch() {
        let plugin = OfficePlugin::new();
        let meta = plugin.metadata();
        assert_eq!(meta.name, "office");

        let caps = plugin.capabilities();
        let cap_names: Vec<&str> = caps.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            cap_names,
            vec![
                "office_inspect_sheet",
                "office_edit_cells",
                "office_inspect_doc",
                "office_edit_doc",
                "office_inspect_slides",
                "office_edit_slides",
            ]
        );
        assert!(plugin.is_read_only("office_inspect_slides"));
        assert!(!plugin.is_read_only("office_edit_slides"));
        for cap in &caps {
            assert!(
                cap.description.len() <= 120,
                "description for {} exceeds 120 chars ({})",
                cap.name,
                cap.description.len()
            );
        }

        let shell = DummyShell;
        let err = plugin
            .invoke("nonexistent_cap", json!({}), &shell)
            .await
            .expect_err("unknown capability must fail");
        assert!(matches!(err, CuError::InvalidInput(_)));

        let zero_block = plugin
            .invoke(
                "office_inspect_doc",
                json!({ "path": "/tmp/a.docx", "start_block": 0 }),
                &shell,
            )
            .await
            .expect_err("start_block 0 must fail 1-based bounds check");
        assert!(matches!(zero_block, CuError::InvalidInput(_)));

        let bad_max = plugin
            .invoke(
                "office_inspect_doc",
                json!({ "path": "/tmp/a.docx", "max_blocks": 201 }),
                &shell,
            )
            .await
            .expect_err("max_blocks > 200 must fail bounds check");
        assert!(matches!(bad_max, CuError::InvalidInput(_)));

        let zero_slide = plugin
            .invoke(
                "office_inspect_slides",
                json!({ "path": "/tmp/a.pptx", "slide_start": 0 }),
                &shell,
            )
            .await
            .expect_err("slide_start 0 must fail 1-based bounds check");
        assert!(matches!(zero_slide, CuError::InvalidInput(_)));

        let bad_limit = plugin
            .invoke(
                "office_inspect_slides",
                json!({ "path": "/tmp/a.pptx", "slide_limit": 201 }),
                &shell,
            )
            .await
            .expect_err("slide_limit > 200 must fail bounds check");
        assert!(matches!(bad_limit, CuError::InvalidInput(_)));
    }
}
