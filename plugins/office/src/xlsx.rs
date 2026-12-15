use async_trait::async_trait;
use axp_cu_core::{
    CuError, CuPlugin, CuResult, PluginCapabilitySpec, PluginMetadata, ShellExecutor,
};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const MAX_CELL_COL_LEN: usize = 3;
const MAX_CELL_ROW: u32 = 1_048_576;

const INSPECT_SCRIPT: &str = r#"
import base64, json, os, re, subprocess, sys, zipfile
import xml.etree.ElementTree as ET

MAIN_NS = "http://schemas.openxmlformats.org/spreadsheetml/2006/main"
REL_NS = "http://schemas.openxmlformats.org/officeDocument/2006/relationships"

def normalize_target(target):
    t = target.lstrip("/")
    if t.startswith("xl/"):
        return t
    return "xl/" + t.lstrip("./")

def parse_num(text):
    if re.fullmatch(r"-?\d+", text):
        return int(text)
    try:
        return float(text)
    except ValueError:
        return text

payload = json.loads(base64.b64decode(sys.argv[2]).decode("utf-8"))
path = os.path.abspath(payload["path"])
req_sheet = payload.get("sheet")
start_row = max(1, int(payload.get("start_row", 1)))
max_rows = max(1, min(200, int(payload.get("max_rows", 60))))

if not os.path.isfile(path):
    sys.stderr.write(f"workbook not found: {path}\n")
    sys.exit(1)

dirname = os.path.dirname(path)
basename = os.path.basename(path)
lock_path = os.path.join(dirname, f".~lock.{basename}#")
lock_exists = os.path.exists(lock_path)
pg = subprocess.run(["pgrep", "-f", "soffice.bin"], capture_output=True)
libreoffice_open = lock_exists or (pg.returncode == 0)

with zipfile.ZipFile(path, "r") as zf:
    names = set(zf.namelist())
    if "xl/workbook.xml" not in names or "xl/_rels/workbook.xml.rels" not in names:
        sys.stderr.write("invalid xlsx: missing workbook.xml or rels\n")
        sys.exit(1)

    rels_root = ET.fromstring(zf.read("xl/_rels/workbook.xml.rels"))
    rel_map = {}
    for rel in rels_root:
        rid = rel.get("Id")
        tgt = rel.get("Target")
        if rid and tgt:
            rel_map[rid] = normalize_target(tgt)

    wb_root = ET.fromstring(zf.read("xl/workbook.xml"))
    sheets_meta = []
    for sh in wb_root.findall(f".//{{{MAIN_NS}}}sheets/{{{MAIN_NS}}}sheet"):
        name = sh.get("name")
        rid = sh.get(f"{{{REL_NS}}}id")
        if name and rid and rid in rel_map:
            sheets_meta.append((name, rel_map[rid]))

    if not sheets_meta:
        sys.stderr.write("no worksheets found in workbook\n")
        sys.exit(1)

    sheet_names = [s[0] for s in sheets_meta]
    active_idx = 0
    wb_view = wb_root.find(f".//{{{MAIN_NS}}}bookViews/{{{MAIN_NS}}}workbookView")
    if wb_view is not None and wb_view.get("activeTab") is not None:
        try:
            active_idx = int(wb_view.get("activeTab"))
        except ValueError:
            active_idx = 0
    if active_idx < 0 or active_idx >= len(sheets_meta):
        active_idx = 0

    if req_sheet is not None:
        matched = [pair for pair in sheets_meta if pair[0] == req_sheet]
        if not matched:
            sys.stderr.write(f"sheet {req_sheet!r} not found; available: {sheet_names}\n")
            sys.exit(1)
        active_sheet, sheet_path = matched[0]
    else:
        active_sheet, sheet_path = sheets_meta[active_idx]

    shared_strings = []
    if "xl/sharedStrings.xml" in names:
        ss_root = ET.fromstring(zf.read("xl/sharedStrings.xml"))
        for si in ss_root.findall(f"{{{MAIN_NS}}}si"):
            shared_strings.append("".join(t.text or "" for t in si.iter(f"{{{MAIN_NS}}}t")))

    if sheet_path not in names:
        sys.stderr.write(f"worksheet entry missing in zip: {sheet_path}\n")
        sys.exit(1)

    ws_root = ET.fromstring(zf.read(sheet_path))
    sheet_data = ws_root.find(f"{{{MAIN_NS}}}sheetData")
    non_empty_rows = []

    if sheet_data is not None:
        fallback_row = 0
        for row_el in sheet_data.findall(f"{{{MAIN_NS}}}row"):
            fallback_row += 1
            r_attr = row_el.get("r")
            row_num = int(r_attr) if (r_attr and r_attr.isdigit()) else fallback_row
            row_map = {"_r": row_num}
            for c_el in row_el.findall(f"{{{MAIN_NS}}}c"):
                ref = c_el.get("r", "")
                col_match = re.match(r"([A-Za-z]+)", ref)
                col_key = col_match.group(1).upper() if col_match else ref
                t_attr = c_el.get("t", "n")
                f_el = c_el.find(f"{{{MAIN_NS}}}f")
                v_el = c_el.find(f"{{{MAIN_NS}}}v")
                is_el = c_el.find(f"{{{MAIN_NS}}}is")
                if f_el is None and v_el is None and is_el is None:
                    continue

                val = None
                if t_attr == "s" and v_el is not None and v_el.text is not None:
                    try:
                        idx = int(v_el.text)
                        if 0 <= idx < len(shared_strings):
                            val = shared_strings[idx]
                    except ValueError:
                        val = v_el.text
                elif t_attr == "inlineStr" and is_el is not None:
                    val = "".join(t.text or "" for t in is_el.iter(f"{{{MAIN_NS}}}t"))
                elif t_attr == "b" and v_el is not None:
                    val = v_el.text == "1"
                elif t_attr in ("str", "e") and v_el is not None:
                    val = v_el.text or ""
                elif v_el is not None and v_el.text is not None:
                    val = parse_num(v_el.text)

                if f_el is not None:
                    f_text = f_el.text or ""
                    f_str = f_text if f_text.startswith("=") else f"={f_text}"
                    if val is not None:
                        row_map[col_key] = {"v": val, "f": f_str}
                    else:
                        row_map[col_key] = f_str
                else:
                    row_map[col_key] = val

            if len(row_map) > 1:
                non_empty_rows.append(row_map)

    total_rows = len(non_empty_rows)
    start_idx = start_row - 1
    page_rows = non_empty_rows[start_idx : start_idx + max_rows]
    returned_rows = len(page_rows)
    has_more = (start_idx + returned_rows) < total_rows
    next_start_row = (start_row + returned_rows) if has_more else None

print(json.dumps({
    "sheets": sheet_names,
    "active_sheet": active_sheet,
    "libreoffice_open": libreoffice_open,
    "total_rows": total_rows,
    "start_row": start_row,
    "returned_rows": returned_rows,
    "next_start_row": next_start_row,
    "truncated": has_more,
    "rows": page_rows,
}, separators=(",", ":")))
"#;

const EDIT_SCRIPT: &str = r#"
import base64, io, json, os, re, shutil, signal, subprocess, sys, tempfile, time, zipfile
import xml.etree.ElementTree as ET

MAIN_NS = "http://schemas.openxmlformats.org/spreadsheetml/2006/main"
REL_NS = "http://schemas.openxmlformats.org/officeDocument/2006/relationships"
XML_SPACE = "{http://www.w3.org/XML/1998/namespace}space"

def normalize_target(target):
    t = target.lstrip("/")
    if t.startswith("xl/"):
        return t
    return "xl/" + t.lstrip("./")

def register_namespaces_from_bytes(xml_bytes):
    seen = {}
    for _, elem in ET.iterparse(io.BytesIO(xml_bytes), events=("start-ns",)):
        prefix, uri = elem
        if prefix not in seen:
            seen[prefix] = uri
    for prefix, uri in seen.items():
        ET.register_namespace(prefix, uri)

def col_to_num(col_str):
    n = 0
    for ch in col_str:
        n = n * 26 + (ord(ch) - ord("A") + 1)
    return n

def parse_cell_ref(ref):
    m = re.fullmatch(r"([A-Z]{1,3})([1-9]\d*)", ref)
    if not m:
        raise ValueError(f"invalid cell reference: {ref!r}")
    return col_to_num(m.group(1)), int(m.group(2))

payload = json.loads(base64.b64decode(sys.argv[2]).decode("utf-8"))
path = os.path.abspath(payload["path"])
req_sheet = payload.get("sheet")
edits = payload["edits"]
reopen = payload.get("reopen")
recalc_save = bool(payload.get("recalc_save", False))

if not os.path.isfile(path):
    sys.stderr.write(f"workbook not found: {path}\n")
    sys.exit(1)

dirname = os.path.dirname(path) or "."
basename = os.path.basename(path)
lock_path = os.path.join(dirname, f".~lock.{basename}#")
before_mtime_ns = os.stat(path).st_mtime_ns

# Close running LibreOffice instance if holding a lock or open on the file.
had_lock = os.path.lexists(lock_path)
pg = subprocess.run(["pgrep", "-f", "soffice.bin"], capture_output=True, text=True)
lo_pids = [int(p) for p in pg.stdout.split() if p.isdigit()]
if had_lock or lo_pids:
    for pid in lo_pids:
        try:
            os.kill(pid, signal.SIGTERM)
        except OSError:
            pass
    deadline = time.time() + 5.0
    while time.time() < deadline:
        alive = []
        for pid in lo_pids:
            try:
                os.kill(pid, 0)
                alive.append(pid)
            except OSError:
                pass
        if not alive:
            break
        time.sleep(0.1)
    if os.path.lexists(lock_path):
        try:
            os.remove(lock_path)
        except OSError:
            pass

fd, tmp_path = tempfile.mkstemp(prefix=".axp_xlsx_", suffix=".xlsx", dir=dirname)
os.close(fd)
try:
    with zipfile.ZipFile(path, "r") as zin:
        entries = zin.infolist()
        names = {info.filename for info in entries}
        if "xl/workbook.xml" not in names or "xl/_rels/workbook.xml.rels" not in names:
            sys.stderr.write("invalid xlsx: missing workbook.xml or rels\n")
            sys.exit(1)

        rels_root = ET.fromstring(zin.read("xl/_rels/workbook.xml.rels"))
        rel_map = {}
        for rel in rels_root:
            rid = rel.get("Id")
            tgt = rel.get("Target")
            if rid and tgt:
                rel_map[rid] = normalize_target(tgt)

        wb_root = ET.fromstring(zin.read("xl/workbook.xml"))
        sheets_meta = []
        for sh in wb_root.findall(f".//{{{MAIN_NS}}}sheets/{{{MAIN_NS}}}sheet"):
            name = sh.get("name")
            rid = sh.get(f"{{{REL_NS}}}id")
            if name and rid and rid in rel_map:
                sheets_meta.append((name, rel_map[rid]))

        if not sheets_meta:
            sys.stderr.write("no worksheets found in workbook\n")
            sys.exit(1)

        active_idx = 0
        wb_view = wb_root.find(f".//{{{MAIN_NS}}}bookViews/{{{MAIN_NS}}}workbookView")
        if wb_view is not None and wb_view.get("activeTab") is not None:
            try:
                active_idx = int(wb_view.get("activeTab"))
            except ValueError:
                active_idx = 0
        if active_idx < 0 or active_idx >= len(sheets_meta):
            active_idx = 0

        if req_sheet is not None:
            matched = [pair for pair in sheets_meta if pair[0] == req_sheet]
            if not matched:
                sheet_names = [s[0] for s in sheets_meta]
                sys.stderr.write(f"sheet {req_sheet!r} not found; available: {sheet_names}\n")
                sys.exit(1)
            target_sheet, target_zip_path = matched[0]
        else:
            target_sheet, target_zip_path = sheets_meta[active_idx]

        if target_zip_path not in names:
            sys.stderr.write(f"worksheet entry missing in zip: {target_zip_path}\n")
            sys.exit(1)

        has_shared_strings = "xl/sharedStrings.xml" in names
        ss_bytes = zin.read("xl/sharedStrings.xml") if has_shared_strings else None
        ss_root = ET.fromstring(ss_bytes) if ss_bytes is not None else None
        plain_index = {}
        ss_count = 0
        ss_unique = 0
        if ss_root is not None:
            si_list = ss_root.findall(f"{{{MAIN_NS}}}si")
            ss_unique = len(si_list)
            try:
                ss_count = int(ss_root.get("count", str(ss_unique)))
            except ValueError:
                ss_count = ss_unique
            for idx, si in enumerate(si_list):
                children = list(si)
                if len(children) == 1 and children[0].tag == f"{{{MAIN_NS}}}t":
                    txt = children[0].text or ""
                    if txt not in plain_index:
                        plain_index[txt] = idx
        ss_modified = False

        ws_bytes = zin.read(target_zip_path)
        ws_root = ET.fromstring(ws_bytes)
        sheet_data = ws_root.find(f"{{{MAIN_NS}}}sheetData")
        if sheet_data is None:
            sheet_data = ET.SubElement(ws_root, f"{{{MAIN_NS}}}sheetData")

        row_map = {}
        for row_el in sheet_data.findall(f"{{{MAIN_NS}}}row"):
            r_attr = row_el.get("r")
            if r_attr and r_attr.isdigit():
                row_map[int(r_attr)] = row_el

        def get_or_insert_row(row_num):
            if row_num in row_map:
                return row_map[row_num]
            new_row = ET.Element(f"{{{MAIN_NS}}}row", {"r": str(row_num)})
            children = list(sheet_data)
            insert_idx = len(children)
            for idx, child in enumerate(children):
                if child.tag == f"{{{MAIN_NS}}}row":
                    r_val = child.get("r")
                    if r_val and r_val.isdigit() and int(r_val) > row_num:
                        insert_idx = idx
                        break
            sheet_data.insert(insert_idx, new_row)
            row_map[row_num] = new_row
            return new_row

        def get_or_insert_cell(row_el, cell_ref, col_num):
            children = list(row_el)
            insert_idx = len(children)
            for idx, child in enumerate(children):
                if child.tag == f"{{{MAIN_NS}}}c":
                    cref = child.get("r", "")
                    if cref == cell_ref:
                        return child
                    try:
                        c_col, _ = parse_cell_ref(cref)
                        if c_col > col_num:
                            insert_idx = idx
                            break
                    except ValueError:
                        pass
            new_cell = ET.Element(f"{{{MAIN_NS}}}c", {"r": cell_ref})
            row_el.insert(insert_idx, new_cell)
            return new_cell

        for edit in edits:
            cell_ref = edit["cell"]
            col_num, row_num = parse_cell_ref(cell_ref)
            row_el = get_or_insert_row(row_num)
            c_el = get_or_insert_cell(row_el, cell_ref, col_num)

            for tag_name in ("f", "v", "is"):
                for old_child in list(c_el.findall(f"{{{MAIN_NS}}}{tag_name}")):
                    c_el.remove(old_child)

            formula = edit.get("formula")
            if formula is not None:
                f_text = formula[1:] if formula.startswith("=") else formula
                c_el.attrib.pop("t", None)
                f_el = ET.SubElement(c_el, f"{{{MAIN_NS}}}f")
                f_el.text = f_text
            else:
                val = edit.get("value")
                if val is None:
                    c_el.attrib.pop("t", None)
                elif isinstance(val, bool):
                    c_el.set("t", "b")
                    v_el = ET.SubElement(c_el, f"{{{MAIN_NS}}}v")
                    v_el.text = "1" if val else "0"
                elif isinstance(val, (int, float)):
                    c_el.attrib.pop("t", None)
                    v_el = ET.SubElement(c_el, f"{{{MAIN_NS}}}v")
                    v_el.text = str(val)
                else:
                    s_val = str(val)
                    if ss_root is not None:
                        if s_val in plain_index:
                            s_idx = plain_index[s_val]
                        else:
                            si_el = ET.SubElement(ss_root, f"{{{MAIN_NS}}}si")
                            t_el = ET.SubElement(si_el, f"{{{MAIN_NS}}}t")
                            if s_val != s_val.strip():
                                t_el.set(XML_SPACE, "preserve")
                            t_el.text = s_val
                            s_idx = ss_unique
                            plain_index[s_val] = s_idx
                            ss_unique += 1
                        ss_count += 1
                        ss_root.set("count", str(ss_count))
                        ss_root.set("uniqueCount", str(ss_unique))
                        ss_modified = True
                        c_el.set("t", "s")
                        v_el = ET.SubElement(c_el, f"{{{MAIN_NS}}}v")
                        v_el.text = str(s_idx)
                    else:
                        c_el.set("t", "inlineStr")
                        is_el = ET.SubElement(c_el, f"{{{MAIN_NS}}}is")
                        t_el = ET.SubElement(is_el, f"{{{MAIN_NS}}}t")
                        if s_val != s_val.strip():
                            t_el.set(XML_SPACE, "preserve")
                        t_el.text = s_val

        register_namespaces_from_bytes(ws_bytes)
        new_ws_bytes = ET.tostring(ws_root, encoding="utf-8", xml_declaration=True)

        new_ss_bytes = None
        if ss_modified and ss_bytes is not None and ss_root is not None:
            register_namespaces_from_bytes(ss_bytes)
            new_ss_bytes = ET.tostring(ss_root, encoding="utf-8", xml_declaration=True)

        with zipfile.ZipFile(tmp_path, "w") as zout:
            for info in entries:
                if info.filename == target_zip_path:
                    data = new_ws_bytes
                elif new_ss_bytes is not None and info.filename == "xl/sharedStrings.xml":
                    data = new_ss_bytes
                else:
                    data = zin.read(info.filename)
                zout.writestr(info, data, compress_type=info.compress_type)

        with zipfile.ZipFile(tmp_path, "r") as zcheck:
            bad = zcheck.testzip()
            if bad is not None:
                raise RuntimeError(f"corrupt zip entry after write: {bad}")

    os.replace(tmp_path, path)
finally:
    if os.path.exists(tmp_path):
        try:
            os.remove(tmp_path)
        except OSError:
            pass

should_reopen = reopen if reopen is not None else (had_lock or bool(lo_pids))
reopened = False
if should_reopen and shutil.which("libreoffice"):
    proc = subprocess.Popen(
        ["libreoffice", "--norestore", path],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        start_new_session=True,
    )
    deadline = time.time() + 5.0
    while time.time() < deadline:
        if os.path.lexists(lock_path) or proc.poll() is not None:
            break
        time.sleep(0.1)
    reopened = True
    if recalc_save and shutil.which("xdotool"):
        time.sleep(0.4)
        subprocess.run(["xdotool", "key", "ctrl+s"], capture_output=True)

after_stat = os.stat(path)
print(json.dumps({
    "ok": True,
    "result": {
        "path": path,
        "sheet": target_sheet,
        "edits_applied": len(edits),
    },
    "verification": {
        "verified": after_stat.st_mtime_ns >= before_mtime_ns,
        "before_mtime_ns": before_mtime_ns,
        "after_mtime_ns": after_stat.st_mtime_ns,
        "after_size_bytes": after_stat.st_size,
        "reopened": reopened,
    },
}, separators=(",", ":")))
"#;

/// Single cell edit request for [`edit_cells`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CellEdit {
    pub cell: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formula: Option<String>,
}

/// Optional Office (`.xlsx`) plugin implementing [`CuPlugin`].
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
            description: "Optional Office (.xlsx) spreadsheet inspection and coherent editing"
                .to_string(),
        }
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
            _ => Err(CuError::InvalidInput(format!(
                "unknown office plugin capability: {capability}"
            ))),
        }
    }
}

fn require_non_empty_str<'a>(args: &'a Value, field: &str) -> CuResult<&'a str> {
    let val = args
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| CuError::InvalidInput(format!("missing or non-string field `{field}`")))?;
    if val.trim().is_empty() {
        return Err(CuError::InvalidInput(format!(
            "`{field}` must not be empty"
        )));
    }
    Ok(val)
}

fn optional_str<'a>(args: &'a Value, field: &str) -> CuResult<Option<&'a str>> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(CuError::InvalidInput(format!(
            "field `{field}` must be a string"
        ))),
    }
}

fn optional_bool(args: &Value, field: &str) -> CuResult<Option<bool>> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(CuError::InvalidInput(format!(
            "field `{field}` must be a boolean"
        ))),
    }
}

fn optional_usize_range(
    args: &Value,
    field: &str,
    min: usize,
    max: usize,
    default: usize,
) -> CuResult<usize> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(default),
        Some(val) => {
            let raw = val.as_u64().ok_or_else(|| {
                CuError::InvalidInput(format!("field `{field}` must be a positive integer"))
            })?;
            let n = usize::try_from(raw).map_err(|_| {
                CuError::InvalidInput(format!("`{field}` value {raw} out of range"))
            })?;
            if !(min..=max).contains(&n) {
                return Err(CuError::InvalidInput(format!(
                    "`{field}` value {n} out of range [{min}, {max}]"
                )));
            }
            Ok(n)
        }
    }
}

pub(crate) fn build_python_command(script: &str, payload: &Value) -> CuResult<String> {
    let payload_json = serde_json::to_vec(payload)
        .map_err(|e| CuError::InvalidInput(format!("failed to serialize payload: {e}")))?;
    let payload_b64 = base64::engine::general_purpose::STANDARD.encode(payload_json);
    let script_b64 = base64::engine::general_purpose::STANDARD.encode(script.as_bytes());
    Ok(format!(
        "python3 -c 'import base64,sys; exec(base64.b64decode(sys.argv[1]).decode(\"utf-8\"))' {script_b64} {payload_b64}"
    ))
}

async fn run_python_json<B: ShellExecutor + ?Sized>(
    backend: &B,
    script: &str,
    payload: &Value,
    context: &str,
) -> CuResult<Value> {
    let cmd = build_python_command(script, payload)?;
    let res = backend.exec_shell(&cmd).await?;
    if res.returncode != 0 {
        let detail = if !res.error.trim().is_empty() {
            res.error.trim()
        } else {
            res.output.trim()
        };
        return Err(CuError::Backend(format!(
            "{context} script failed (exit {}): {detail}",
            res.returncode
        )));
    }
    serde_json::from_str(res.output.trim())
        .map_err(|e| CuError::Protocol(format!("invalid JSON from {context} script: {e}")))
}

/// Parses cell edits from either an array of [`CellEdit`] objects or a shorthand
/// `{ "B3": "Primary", "C3": 42, "D3": { "formula": "=SUM(B1:B2)" } }` object.
pub fn parse_cell_edits(val: &Value) -> CuResult<Vec<CellEdit>> {
    match val {
        Value::Array(arr) => {
            if arr.is_empty() {
                return Err(CuError::InvalidInput(
                    "edits array must not be empty".to_string(),
                ));
            }
            let mut edits = Vec::with_capacity(arr.len());
            for item in arr {
                let mut edit: CellEdit = serde_json::from_value(item.clone())
                    .map_err(|e| CuError::InvalidInput(format!("invalid cell edit: {e}")))?;
                edit.cell = validate_cell_ref(&edit.cell)?;
                edits.push(edit);
            }
            Ok(edits)
        }
        Value::Object(map) => {
            if map.is_empty() {
                return Err(CuError::InvalidInput(
                    "edits object must not be empty".to_string(),
                ));
            }
            let mut edits = Vec::with_capacity(map.len());
            for (key, v) in map {
                let cell = validate_cell_ref(key)?;
                let (value, formula) = match v {
                    Value::Object(obj)
                        if obj.contains_key("value") || obj.contains_key("formula") =>
                    {
                        let value = obj.get("value").cloned();
                        let formula = match obj.get("formula") {
                            Some(Value::String(s)) => Some(s.clone()),
                            Some(_) => {
                                return Err(CuError::InvalidInput(format!(
                                    "formula for cell {cell} must be a string"
                                )));
                            }
                            None => None,
                        };
                        (value, formula)
                    }
                    _ => (Some(v.clone()), None),
                };
                edits.push(CellEdit {
                    cell,
                    value,
                    formula,
                });
            }
            Ok(edits)
        }
        _ => Err(CuError::InvalidInput(
            "edits must be an array or object".to_string(),
        )),
    }
}

/// Validates and normalizes an Excel/Calc A1-style cell reference (e.g. `A1`, `BC42`).
pub fn validate_cell_ref(cell: &str) -> CuResult<String> {
    if cell.is_empty() || !cell.is_ascii() {
        return Err(CuError::InvalidInput(format!(
            "invalid cell reference: {cell:?}"
        )));
    }

    let split_idx = cell
        .bytes()
        .position(|b| !b.is_ascii_alphabetic())
        .unwrap_or(cell.len());
    let (col, row_str) = cell.split_at(split_idx);

    if col.is_empty() || col.len() > MAX_CELL_COL_LEN {
        return Err(CuError::InvalidInput(format!(
            "invalid cell column in reference: {cell:?}"
        )));
    }

    if row_str.is_empty()
        || row_str.starts_with('0')
        || !row_str.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(CuError::InvalidInput(format!(
            "invalid cell row in reference: {cell:?}"
        )));
    }

    let row_num: u32 = row_str
        .parse()
        .map_err(|_| CuError::InvalidInput(format!("invalid cell row in reference: {cell:?}")))?;
    if row_num == 0 || row_num > MAX_CELL_ROW {
        return Err(CuError::InvalidInput(format!(
            "cell row out of range [1, {MAX_CELL_ROW}] in reference: {cell:?}"
        )));
    }

    Ok(format!("{}{}", col.to_ascii_uppercase(), row_str))
}

fn build_inspect_payload(
    path: &str,
    sheet: Option<&str>,
    start_row: usize,
    max_rows: usize,
) -> Value {
    json!({
        "path": path,
        "sheet": sheet,
        "start_row": start_row.max(1),
        "max_rows": max_rows.clamp(1, 200),
    })
}

/// Inspects an `.xlsx` workbook in the target environment via pure-stdlib Python 3.
pub async fn inspect_sheet<B: ShellExecutor + ?Sized>(
    backend: &B,
    path: &str,
    sheet: Option<&str>,
    start_row: usize,
    max_rows: usize,
) -> CuResult<Value> {
    if path.trim().is_empty() {
        return Err(CuError::InvalidInput(
            "workbook `path` must not be empty".to_string(),
        ));
    }
    let payload = build_inspect_payload(path, sheet, start_row, max_rows);
    run_python_json(backend, INSPECT_SCRIPT, &payload, "office").await
}

/// Atomically edits cells in an `.xlsx` workbook in the target environment.
pub async fn edit_cells<B: ShellExecutor + ?Sized>(
    backend: &B,
    path: &str,
    sheet: Option<&str>,
    edits: &[CellEdit],
    reopen: Option<bool>,
) -> CuResult<Value> {
    if path.trim().is_empty() {
        return Err(CuError::InvalidInput(
            "workbook `path` must not be empty".to_string(),
        ));
    }
    if edits.is_empty() {
        return Err(CuError::InvalidInput(
            "`edits` must contain at least one cell edit".to_string(),
        ));
    }

    let mut normalized_edits = Vec::with_capacity(edits.len());
    let mut recalc_save = false;
    for edit in edits {
        let cell = validate_cell_ref(&edit.cell)?;
        if edit.value.is_none() && edit.formula.is_none() {
            return Err(CuError::InvalidInput(format!(
                "edit for cell {cell} must specify `value` or `formula`"
            )));
        }
        if let Some(formula) = &edit.formula {
            if formula.trim().is_empty() {
                return Err(CuError::InvalidInput(format!(
                    "formula for cell {cell} must not be empty"
                )));
            }
            recalc_save = true;
        }
        normalized_edits.push(CellEdit {
            cell,
            value: edit.value.clone(),
            formula: edit.formula.clone(),
        });
    }

    let payload = json!({
        "path": path,
        "sheet": sheet,
        "edits": normalized_edits,
        "reopen": reopen,
        "recalc_save": recalc_save,
    });
    run_python_json(backend, EDIT_SCRIPT, &payload, "office edit").await
}

#[cfg(test)]
mod tests {
    use axp_cu_core::{BoxFuture, CuError, CuPlugin, CuResult, ExecResult, ShellExecutor};
    use base64::Engine as _;
    use serde_json::{Value, json};

    use super::{
        CellEdit, OfficePlugin, build_inspect_payload, build_python_command, parse_cell_edits,
        validate_cell_ref,
    };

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

    #[test]
    fn cell_ref_validation_and_payload_encoding() {
        assert_eq!(validate_cell_ref("A1").expect("A1"), "A1");
        assert_eq!(validate_cell_ref("BC42").expect("BC42"), "BC42");
        assert_eq!(validate_cell_ref("bc42").expect("bc42"), "BC42");
        assert_eq!(validate_cell_ref("XFD1048576").expect("max"), "XFD1048576");

        for invalid in [
            "", "1A", "A0", "A", "42", "A1:B2", "A 1", "$A$1", "AAAA1", "A1048577", "A-1",
        ] {
            assert!(
                validate_cell_ref(invalid).is_err(),
                "expected invalid ref error for {invalid:?}"
            );
        }

        let dangerous_path = "/tmp/my 'quoted' \"file\" $(whoami).xlsx";
        let payload = json!({
            "path": dangerous_path,
            "sheet": "Q1 'Revenue'",
            "edits": [{ "cell": "BC42", "value": "hello; rm -rf /" }],
        });
        let cmd = build_python_command("print(1)", &payload).expect("build command");
        assert!(!cmd.contains("quoted"));
        assert!(!cmd.contains("whoami"));
        assert!(!cmd.contains("rm -rf"));

        let parts: Vec<&str> = cmd.split_whitespace().collect();
        let payload_b64 = parts.last().expect("payload b64 arg");
        let decoded_bytes = base64::engine::general_purpose::STANDARD
            .decode(payload_b64)
            .expect("decode payload b64");
        let decoded: Value = serde_json::from_slice(&decoded_bytes).expect("parse payload json");
        assert_eq!(decoded["path"], dangerous_path);
        assert_eq!(decoded["sheet"], "Q1 'Revenue'");
        assert_eq!(decoded["edits"][0]["cell"], "BC42");
    }

    #[test]
    fn parse_cell_edits_formats_and_validation() {
        let arr = json!([
            { "cell": "b3", "value": "Primary" },
            { "cell": "D3", "formula": "=SUM(B1:B2)" }
        ]);
        let parsed = parse_cell_edits(&arr).expect("array edits");
        assert_eq!(
            parsed,
            vec![
                CellEdit {
                    cell: "B3".to_string(),
                    value: Some(json!("Primary")),
                    formula: None,
                },
                CellEdit {
                    cell: "D3".to_string(),
                    value: None,
                    formula: Some("=SUM(B1:B2)".to_string()),
                },
            ]
        );

        let obj = json!({
            "B3": "Primary",
            "C3": 42,
            "D3": { "formula": "=SUM(B1:B2)" }
        });
        let parsed_obj = parse_cell_edits(&obj).expect("object shorthand edits");
        assert_eq!(parsed_obj.len(), 3);
        assert!(parsed_obj.contains(&CellEdit {
            cell: "B3".to_string(),
            value: Some(json!("Primary")),
            formula: None,
        }));
        assert!(parsed_obj.contains(&CellEdit {
            cell: "C3".to_string(),
            value: Some(json!(42)),
            formula: None,
        }));
        assert!(parsed_obj.contains(&CellEdit {
            cell: "D3".to_string(),
            value: None,
            formula: Some("=SUM(B1:B2)".to_string()),
        }));

        for invalid in [
            json!([]),
            json!({}),
            json!("B3"),
            json!([{ "cell": "INVALID", "value": 1 }]),
            json!({ "1A": "bad" }),
            json!({ "A1": { "formula": 123 } }),
        ] {
            assert!(
                parse_cell_edits(&invalid).is_err(),
                "expected error for {invalid}"
            );
        }
    }

    #[test]
    fn inspect_sheet_pagination_payload_and_clamping() {
        let p_low = build_inspect_payload("/tmp/a.xlsx", None, 0, 0);
        assert_eq!(p_low["start_row"], 1);
        assert_eq!(p_low["max_rows"], 1);

        let p_high = build_inspect_payload("/tmp/a.xlsx", Some("Data"), 5, 500);
        assert_eq!(p_high["sheet"], "Data");
        assert_eq!(p_high["start_row"], 5);
        assert_eq!(p_high["max_rows"], 200);

        let p_mid = build_inspect_payload("/tmp/a.xlsx", None, 61, 60);
        assert_eq!(p_mid["start_row"], 61);
        assert_eq!(p_mid["max_rows"], 60);
    }

    #[tokio::test]
    async fn office_plugin_metadata_capabilities_and_dispatch() {
        let plugin = OfficePlugin::new();
        let meta = plugin.metadata();
        assert_eq!(meta.name, "office");

        let caps = plugin.capabilities();
        let cap_names: Vec<&str> = caps.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(cap_names, vec!["office_inspect_sheet", "office_edit_cells"]);

        let shell = DummyShell;
        let err = plugin
            .invoke("nonexistent_cap", json!({}), &shell)
            .await
            .expect_err("unknown capability must fail");
        assert!(matches!(err, CuError::InvalidInput(_)));
    }
}
