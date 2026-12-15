use axp_cu_core::{CuError, CuResult, ShellExecutor};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::xlsx::run_python_json;

const INSPECT_DOC_SCRIPT: &str = r#"
import base64, json, os, subprocess, sys, zipfile
import xml.etree.ElementTree as ET

W_NS = "http://schemas.openxmlformats.org/wordprocessingml/2006/main"

def extract_p_text(p_el):
    parts = []
    for elem in p_el.iter():
        if elem.tag == f"{{{W_NS}}}t":
            if elem.text:
                parts.append(elem.text)
        elif elem.tag == f"{{{W_NS}}}tab":
            parts.append("\t")
        elif elem.tag in (f"{{{W_NS}}}br", f"{{{W_NS}}}cr"):
            parts.append("\n")
    return "".join(parts)

def extract_p_style(p_el):
    ppr = p_el.find(f"{{{W_NS}}}pPr")
    if ppr is None:
        return None, False
    pstyle = ppr.find(f"{{{W_NS}}}pStyle")
    style_val = pstyle.get(f"{{{W_NS}}}val") if pstyle is not None else None
    outline = ppr.find(f"{{{W_NS}}}outlineLvl")
    is_heading = outline is not None
    if style_val:
        low = style_val.lower()
        if low.startswith("heading") or low in ("title", "subtitle"):
            is_heading = True
    return style_val, is_heading

payload = json.loads(base64.b64decode(sys.argv[2]).decode("utf-8"))
path = os.path.abspath(payload["path"])
start_block = max(1, int(payload.get("start_block", 1)))
max_blocks = max(1, min(200, int(payload.get("max_blocks", 60))))
include_tables = bool(payload.get("include_tables", True))

if not os.path.isfile(path):
    sys.stderr.write(f"document not found: {path}\n")
    sys.exit(1)

if not zipfile.is_zipfile(path):
    sys.stderr.write(f"invalid docx (not a zip archive): {path}\n")
    sys.exit(1)

dirname = os.path.dirname(path)
basename = os.path.basename(path)
lock_path = os.path.join(dirname, f".~lock.{basename}#")
lock_exists = os.path.exists(lock_path)
try:
    pg_rc = subprocess.run(["pgrep", "-f", "soffice.bin"], capture_output=True).returncode
except OSError:
    pg_rc = 1
libreoffice_open = lock_exists or (pg_rc == 0)

with zipfile.ZipFile(path, "r") as zf:
    names = set(zf.namelist())
    if "word/document.xml" not in names:
        sys.stderr.write("invalid docx: missing word/document.xml\n")
        sys.exit(1)

    doc_root = ET.fromstring(zf.read("word/document.xml"))
    body = doc_root.find(f"{{{W_NS}}}body")
    if body is None:
        sys.stderr.write("invalid docx: missing w:body\n")
        sys.exit(1)

    blocks = []
    p_idx = 0
    t_idx = 0
    for child in body:
        if child.tag == f"{{{W_NS}}}p":
            text = extract_p_text(child)
            style_val, is_heading = extract_p_style(child)
            entry = {
                "block_index": len(blocks) + 1,
                "type": "paragraph",
                "p_index": p_idx,
                "text": text,
            }
            if style_val is not None:
                entry["style"] = style_val
            if is_heading:
                entry["heading"] = True
            blocks.append(entry)
            p_idx += 1
        elif child.tag == f"{{{W_NS}}}tbl":
            if include_tables:
                rows_out = []
                for tr in child.findall(f"{{{W_NS}}}tr"):
                    row_cells = []
                    for tc in tr.findall(f"{{{W_NS}}}tc"):
                        cell_paras = [extract_p_text(p) for p in tc.findall(f"{{{W_NS}}}p")]
                        row_cells.append("\n".join(cell_paras))
                    rows_out.append(row_cells)
                blocks.append({
                    "block_index": len(blocks) + 1,
                    "type": "table",
                    "table_index": t_idx,
                    "rows": rows_out,
                })
            t_idx += 1

    total_blocks = len(blocks)
    start_idx = start_block - 1
    page_blocks = blocks[start_idx : start_idx + max_blocks]
    returned_blocks = len(page_blocks)
    has_more = (start_idx + returned_blocks) < total_blocks
    next_start_block = (start_block + returned_blocks) if has_more else None

print(json.dumps({
    "libreoffice_open": libreoffice_open,
    "total_blocks": total_blocks,
    "total_paragraphs": p_idx,
    "total_tables": t_idx,
    "start_block": start_block,
    "returned_blocks": returned_blocks,
    "next_start_block": next_start_block,
    "truncated": has_more,
    "blocks": page_blocks,
}, separators=(",", ":")))
"#;

const EDIT_DOC_SCRIPT: &str = r#"
import base64, copy, io, json, os, shutil, signal, subprocess, sys, tempfile, time, zipfile
import xml.etree.ElementTree as ET

W_NS = "http://schemas.openxmlformats.org/wordprocessingml/2006/main"
XML_SPACE = "{http://www.w3.org/XML/1998/namespace}space"

def register_namespaces_from_bytes(xml_bytes):
    seen = {}
    for _, elem in ET.iterparse(io.BytesIO(xml_bytes), events=("start-ns",)):
        prefix, uri = elem
        if prefix not in seen:
            seen[prefix] = uri
    for prefix, uri in seen.items():
        try:
            ET.register_namespace(prefix, uri)
        except ValueError:
            pass

def extract_p_text(p_el):
    parts = []
    for elem in p_el.iter():
        if elem.tag == f"{{{W_NS}}}t":
            if elem.text:
                parts.append(elem.text)
        elif elem.tag == f"{{{W_NS}}}tab":
            parts.append("\t")
        elif elem.tag in (f"{{{W_NS}}}br", f"{{{W_NS}}}cr"):
            parts.append("\n")
    return "".join(parts)

def set_p_text(p_el, new_text):
    ppr = p_el.find(f"{{{W_NS}}}pPr")
    first_rpr = None
    for r in p_el.findall(f"{{{W_NS}}}r"):
        rpr = r.find(f"{{{W_NS}}}rPr")
        if rpr is not None:
            first_rpr = copy.deepcopy(rpr)
            break

    for child in list(p_el):
        if child is not ppr:
            p_el.remove(child)

    r_el = ET.SubElement(p_el, f"{{{W_NS}}}r")
    if first_rpr is not None:
        r_el.append(first_rpr)
    t_el = ET.SubElement(r_el, f"{{{W_NS}}}t")
    if new_text != new_text.strip():
        t_el.set(XML_SPACE, "preserve")
    t_el.text = new_text

def set_p_style(p_el, style_val):
    ppr = p_el.find(f"{{{W_NS}}}pPr")
    if ppr is None:
        ppr = ET.Element(f"{{{W_NS}}}pPr")
        p_el.insert(0, ppr)
    pstyle = ppr.find(f"{{{W_NS}}}pStyle")
    if pstyle is None:
        pstyle = ET.Element(f"{{{W_NS}}}pStyle")
        ppr.insert(0, pstyle)
    pstyle.set(f"{{{W_NS}}}val", style_val)

payload = json.loads(base64.b64decode(sys.argv[2]).decode("utf-8"))
path = os.path.abspath(payload["path"])
edits = payload["edits"]
reopen = payload.get("reopen")

if not os.path.isfile(path):
    sys.stderr.write(f"document not found: {path}\n")
    sys.exit(1)

if not zipfile.is_zipfile(path):
    sys.stderr.write(f"invalid docx (not a zip archive): {path}\n")
    sys.exit(1)

dirname = os.path.dirname(path) or "."
basename = os.path.basename(path)
lock_path = os.path.join(dirname, f".~lock.{basename}#")
before_mtime_ns = os.stat(path).st_mtime_ns

had_lock = os.path.lexists(lock_path)
try:
    pg = subprocess.run(["pgrep", "-f", "soffice.bin"], capture_output=True, text=True)
    lo_pids = [int(p) for p in pg.stdout.split() if p.isdigit()]
except OSError:
    lo_pids = []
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

fd, tmp_path = tempfile.mkstemp(prefix=".axp_docx_", suffix=".docx", dir=dirname)
os.close(fd)
replacements_made = 0
try:
    with zipfile.ZipFile(path, "r") as zin:
        entries = zin.infolist()
        names = {info.filename for info in entries}
        if "word/document.xml" not in names:
            sys.stderr.write("invalid docx: missing word/document.xml\n")
            sys.exit(1)

        doc_bytes = zin.read("word/document.xml")
        doc_root = ET.fromstring(doc_bytes)
        body = doc_root.find(f"{{{W_NS}}}body")
        if body is None:
            sys.stderr.write("invalid docx: missing w:body\n")
            sys.exit(1)

        for edit in edits:
            op = edit["op"]
            if op == "replace_text":
                find_str = edit["find"]
                repl_str = edit["replace"]
                remaining = edit.get("count")
                if not find_str:
                    sys.stderr.write("replace_text find must not be empty\n")
                    sys.exit(1)
                if remaining is not None and int(remaining) <= 0:
                    sys.stderr.write("replace_text count must be >= 1\n")
                    sys.exit(1)
                for p_el in body.iter(f"{{{W_NS}}}p"):
                    if remaining is not None and remaining <= 0:
                        break
                    full_text = extract_p_text(p_el)
                    if find_str in full_text:
                        if remaining is None:
                            occ = full_text.count(find_str)
                            new_text = full_text.replace(find_str, repl_str)
                            replacements_made += occ
                        else:
                            occ = min(remaining, full_text.count(find_str))
                            new_text = full_text.replace(find_str, repl_str, occ)
                            replacements_made += occ
                            remaining -= occ
                        set_p_text(p_el, new_text)
            elif op == "set_paragraph":
                idx = int(edit["paragraph_index"])
                paras = [c for c in body if c.tag == f"{{{W_NS}}}p"]
                if idx < 0 or idx >= len(paras):
                    sys.stderr.write(f"paragraph_index {idx} out of range (0..{len(paras)})\n")
                    sys.exit(1)
                set_p_text(paras[idx], edit["text"])
                if edit.get("style") is not None:
                    set_p_style(paras[idx], edit["style"])
            elif op == "insert_paragraph":
                idx = int(edit["paragraph_index"])
                paras = [c for c in body if c.tag == f"{{{W_NS}}}p"]
                if idx < 0 or idx > len(paras):
                    sys.stderr.write(f"insert paragraph_index {idx} out of range (0..={len(paras)})\n")
                    sys.exit(1)
                new_p = ET.Element(f"{{{W_NS}}}p")
                if edit.get("style") is not None:
                    set_p_style(new_p, edit["style"])
                set_p_text(new_p, edit["text"])
                body_children = list(body)
                if idx < len(paras):
                    target_pos = body_children.index(paras[idx])
                    body.insert(target_pos, new_p)
                else:
                    sect_pos = None
                    for i, ch in enumerate(body_children):
                        if ch.tag == f"{{{W_NS}}}sectPr":
                            sect_pos = i
                            break
                    if sect_pos is not None:
                        body.insert(sect_pos, new_p)
                    else:
                        body.append(new_p)
            elif op == "delete_paragraph":
                idx = int(edit["paragraph_index"])
                paras = [c for c in body if c.tag == f"{{{W_NS}}}p"]
                if idx < 0 or idx >= len(paras):
                    sys.stderr.write(f"delete paragraph_index {idx} out of range (0..{len(paras)})\n")
                    sys.exit(1)
                body.remove(paras[idx])
            elif op == "set_table_cell":
                t_idx = int(edit["table_index"])
                r_idx = int(edit["row"])
                c_idx = int(edit["col"])
                tables = [c for c in body if c.tag == f"{{{W_NS}}}tbl"]
                if t_idx < 0 or t_idx >= len(tables):
                    sys.stderr.write(f"table_index {t_idx} out of range (0..{len(tables)})\n")
                    sys.exit(1)
                rows = tables[t_idx].findall(f"{{{W_NS}}}tr")
                if r_idx < 0 or r_idx >= len(rows):
                    sys.stderr.write(f"table row {r_idx} out of range (0..{len(rows)})\n")
                    sys.exit(1)
                cells = rows[r_idx].findall(f"{{{W_NS}}}tc")
                if c_idx < 0 or c_idx >= len(cells):
                    sys.stderr.write(f"table col {c_idx} out of range (0..{len(cells)})\n")
                    sys.exit(1)
                tc = cells[c_idx]
                cell_paras = tc.findall(f"{{{W_NS}}}p")
                if not cell_paras:
                    first_p = ET.SubElement(tc, f"{{{W_NS}}}p")
                else:
                    first_p = cell_paras[0]
                    for extra_p in cell_paras[1:]:
                        tc.remove(extra_p)
                set_p_text(first_p, edit["text"])
            else:
                sys.stderr.write(f"unknown doc edit op: {op!r}\n")
                sys.exit(1)

        register_namespaces_from_bytes(doc_bytes)
        new_doc_bytes = ET.tostring(doc_root, encoding="utf-8", xml_declaration=True)

        with zipfile.ZipFile(tmp_path, "w") as zout:
            for info in entries:
                if info.filename == "word/document.xml":
                    data = new_doc_bytes
                else:
                    data = zin.read(info.filename)
                zout.writestr(info, data, compress_type=info.compress_type)

        with zipfile.ZipFile(tmp_path, "r") as zcheck:
            bad = zcheck.testzip()
            if bad is not None:
                raise RuntimeError(f"corrupt zip entry after write: {bad}")

    os.replace(tmp_path, path)
finally:
    if os.path.lexists(tmp_path):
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

after_stat = os.stat(path)
print(json.dumps({
    "ok": True,
    "result": {
        "path": path,
        "edits_applied": len(edits),
        "replacements": replacements_made,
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

/// Single document edit operation for [`edit_doc`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum DocEdit {
    ReplaceText {
        find: String,
        replace: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        count: Option<usize>,
    },
    SetParagraph {
        paragraph_index: usize,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        style: Option<String>,
    },
    InsertParagraph {
        paragraph_index: usize,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        style: Option<String>,
    },
    DeleteParagraph {
        paragraph_index: usize,
    },
    SetTableCell {
        table_index: usize,
        row: usize,
        col: usize,
        text: String,
    },
}

fn validate_doc_edit(edit: &DocEdit) -> CuResult<()> {
    match edit {
        DocEdit::ReplaceText { find, count, .. } => {
            if find.is_empty() {
                return Err(CuError::InvalidInput(
                    "replace_text `find` must not be empty".to_string(),
                ));
            }
            if matches!(count, Some(0)) {
                return Err(CuError::InvalidInput(
                    "replace_text `count` must be >= 1".to_string(),
                ));
            }
        }
        DocEdit::SetParagraph { style: Some(s), .. }
        | DocEdit::InsertParagraph { style: Some(s), .. }
            if s.trim().is_empty() =>
        {
            return Err(CuError::InvalidInput(
                "paragraph `style` must not be empty".to_string(),
            ));
        }
        _ => {}
    }
    Ok(())
}

/// Parses and validates a non-empty array of [`DocEdit`] operations.
pub fn parse_doc_edits(val: &Value) -> CuResult<Vec<DocEdit>> {
    let arr = val
        .as_array()
        .ok_or_else(|| CuError::InvalidInput("`edits` must be an array".to_string()))?;
    if arr.is_empty() {
        return Err(CuError::InvalidInput(
            "edits array must not be empty".to_string(),
        ));
    }
    let mut edits = Vec::with_capacity(arr.len());
    for item in arr {
        let edit: DocEdit = serde_json::from_value(item.clone())
            .map_err(|e| CuError::InvalidInput(format!("invalid doc edit: {e}")))?;
        validate_doc_edit(&edit)?;
        edits.push(edit);
    }
    Ok(edits)
}

fn build_inspect_doc_payload(
    path: &str,
    start_block: usize,
    max_blocks: usize,
    include_tables: bool,
) -> Value {
    json!({
        "path": path,
        "start_block": start_block.max(1),
        "max_blocks": max_blocks.clamp(1, 200),
        "include_tables": include_tables,
    })
}

/// Inspects a `.docx` document in the target environment via pure-stdlib Python 3.
pub async fn inspect_doc<B: ShellExecutor + ?Sized>(
    backend: &B,
    path: &str,
    start_block: usize,
    max_blocks: usize,
    include_tables: bool,
) -> CuResult<Value> {
    if path.trim().is_empty() {
        return Err(CuError::InvalidInput(
            "`path` must not be empty".to_string(),
        ));
    }
    let payload = build_inspect_doc_payload(path, start_block, max_blocks, include_tables);
    run_python_json(backend, INSPECT_DOC_SCRIPT, &payload, "office inspect doc").await
}

/// Atomically edits a `.docx` document in the target environment.
pub async fn edit_doc<B: ShellExecutor + ?Sized>(
    backend: &B,
    path: &str,
    edits: &[DocEdit],
    reopen: Option<bool>,
) -> CuResult<Value> {
    if path.trim().is_empty() {
        return Err(CuError::InvalidInput(
            "`path` must not be empty".to_string(),
        ));
    }
    if edits.is_empty() {
        return Err(CuError::InvalidInput(
            "edits array must not be empty".to_string(),
        ));
    }
    for edit in edits {
        validate_doc_edit(edit)?;
    }

    let payload = json!({
        "path": path,
        "edits": edits,
        "reopen": reopen,
    });
    run_python_json(backend, EDIT_DOC_SCRIPT, &payload, "office edit doc").await
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use std::process::Command;

    use axp_cu_core::{BoxFuture, CuError, CuResult, ExecResult, ShellExecutor};
    use serde_json::{Value, json};

    use super::{
        DocEdit, EDIT_DOC_SCRIPT, INSPECT_DOC_SCRIPT, build_inspect_doc_payload, edit_doc,
        inspect_doc, parse_doc_edits,
    };
    use crate::xlsx::build_python_command;

    struct LocalPythonShell;

    impl ShellExecutor for LocalPythonShell {
        fn exec_shell(&self, command: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
            let cmd_str = command.to_string();
            Box::pin(async move {
                let output = Command::new("sh")
                    .arg("-c")
                    .arg(&cmd_str)
                    .output()
                    .map_err(|e| CuError::Backend(format!("spawn sh: {e}")))?;
                Ok(ExecResult {
                    status: if output.status.success() {
                        "ok".to_string()
                    } else {
                        "error".to_string()
                    },
                    returncode: output.status.code().unwrap_or(1),
                    output: String::from_utf8_lossy(&output.stdout).into_owned(),
                    error: String::from_utf8_lossy(&output.stderr).into_owned(),
                })
            })
        }
    }

    fn create_minimal_docx(path: &std::path::Path) {
        let script = r#"
import sys, zipfile
doc_xml = '''<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"
            xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <w:body>
    <w:p>
      <w:pPr><w:pStyle w:val="Heading1"/></w:pPr>
      <w:r><w:rPr><w:b/></w:rPr><w:t>Project </w:t></w:r>
      <w:r><w:t>Overview</w:t></w:r>
    </w:p>
    <w:p>
      <w:r><w:t>Initial status is draft.</w:t></w:r>
    </w:p>
    <w:tbl>
      <w:tr>
        <w:tc><w:p><w:r><w:t>Metric</w:t></w:r></w:p></w:tc>
        <w:tc><w:p><w:r><w:t>Value</w:t></w:r></w:p></w:tc>
      </w:tr>
      <w:tr>
        <w:tc><w:p><w:r><w:t>Score</w:t></w:r></w:p></w:tc>
        <w:tc><w:p><w:r><w:t>10</w:t></w:r></w:p></w:tc>
      </w:tr>
    </w:tbl>
    <w:sectPr/>
  </w:body>
</w:document>'''
content_types = '''<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
</Types>'''
with zipfile.ZipFile(sys.argv[1], "w") as zf:
    zf.writestr("[Content_Types].xml", content_types)
    zf.writestr("word/document.xml", doc_xml)
"#;
        let out = Command::new("python3")
            .arg("-c")
            .arg(script)
            .arg(path)
            .output()
            .expect("create minimal docx");
        assert!(
            out.status.success(),
            "failed to create docx: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn parse_doc_edits_variants_and_validation() {
        let input = json!([
            { "op": "replace_text", "find": "draft", "replace": "final" },
            { "op": "set_paragraph", "paragraph_index": 1, "text": "Updated", "style": "Normal" },
            { "op": "insert_paragraph", "paragraph_index": 2, "text": "New para" },
            { "op": "delete_paragraph", "paragraph_index": 0 },
            { "op": "set_table_cell", "table_index": 0, "row": 1, "col": 1, "text": "99" }
        ]);
        let parsed = parse_doc_edits(&input).expect("valid edits");
        assert_eq!(parsed.len(), 5);
        assert!(matches!(parsed[0], DocEdit::ReplaceText { .. }));
        assert!(matches!(parsed[4], DocEdit::SetTableCell { .. }));

        for invalid in [
            json!([]),
            json!({}),
            json!([{ "op": "unknown_op" }]),
            json!([{ "op": "replace_text", "find": "", "replace": "x" }]),
            json!([{ "op": "replace_text", "find": "a", "replace": "b", "count": 0 }]),
            json!([{ "op": "set_paragraph", "paragraph_index": 0, "text": "x", "style": "  " }]),
        ] {
            assert!(
                parse_doc_edits(&invalid).is_err(),
                "expected error for {invalid}"
            );
        }
    }

    #[test]
    fn inspect_doc_payload_clamping() {
        let low = build_inspect_doc_payload("/tmp/a.docx", 0, 0, false);
        assert_eq!(low["start_block"], 1);
        assert_eq!(low["max_blocks"], 1);
        assert_eq!(low["include_tables"], false);

        let high = build_inspect_doc_payload("/tmp/a.docx", 3, 999, true);
        assert_eq!(high["start_block"], 3);
        assert_eq!(high["max_blocks"], 200);
        assert_eq!(high["include_tables"], true);
    }

    #[test]
    fn python_scripts_compile_cleanly() {
        for (name, script) in [
            ("INSPECT_DOC_SCRIPT", INSPECT_DOC_SCRIPT),
            ("EDIT_DOC_SCRIPT", EDIT_DOC_SCRIPT),
        ] {
            let cmd = build_python_command(
                "import sys; compile(sys.stdin.read(), '<test>', 'exec')",
                &json!({}),
            )
            .expect("command");
            let _ = cmd;
            let mut child = Command::new("python3")
                .arg("-c")
                .arg("import sys; compile(sys.stdin.read(), '<docx>', 'exec')")
                .stdin(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .expect("spawn python3");
            child
                .stdin
                .as_mut()
                .expect("stdin")
                .write_all(script.as_bytes())
                .expect("write script");
            let out = child.wait_with_output().expect("wait python3");
            assert!(
                out.status.success(),
                "{name} syntax check failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    #[tokio::test]
    async fn inspect_and_edit_real_minimal_docx() {
        let tmp_dir = std::env::temp_dir();
        let doc_path = tmp_dir.join(format!("axp_cu_test_{}.docx", std::process::id()));
        create_minimal_docx(&doc_path);
        let path_str = doc_path.to_str().expect("utf-8 path").to_string();
        let shell = LocalPythonShell;

        let inspected = inspect_doc(&shell, &path_str, 1, 60, true)
            .await
            .expect("inspect minimal docx");
        assert_eq!(inspected["total_blocks"], 3);
        assert_eq!(inspected["total_paragraphs"], 2);
        assert_eq!(inspected["total_tables"], 1);
        assert_eq!(inspected["blocks"][0]["text"], "Project Overview");
        assert_eq!(inspected["blocks"][0]["style"], "Heading1");
        assert_eq!(inspected["blocks"][0]["heading"], true);
        assert_eq!(inspected["blocks"][2]["type"], "table");
        assert_eq!(inspected["blocks"][2]["rows"][1][1], "10");

        let edits = vec![
            DocEdit::ReplaceText {
                find: "Project Overview".to_string(),
                replace: "Q4 Summary".to_string(),
                count: None,
            },
            DocEdit::SetParagraph {
                paragraph_index: 1,
                text: "Final status is approved.".to_string(),
                style: None,
            },
            DocEdit::InsertParagraph {
                paragraph_index: 2,
                text: "Appendix note.".to_string(),
                style: Some("Normal".to_string()),
            },
            DocEdit::SetTableCell {
                table_index: 0,
                row: 1,
                col: 1,
                text: "99".to_string(),
            },
        ];
        let edited: Value = edit_doc(&shell, &path_str, &edits, Some(false))
            .await
            .expect("edit minimal docx");
        assert_eq!(edited["ok"], true);
        assert_eq!(edited["result"]["edits_applied"], 4);
        assert_eq!(edited["verification"]["verified"], true);

        let after = inspect_doc(&shell, &path_str, 1, 60, true)
            .await
            .expect("re-inspect docx");
        assert_eq!(after["total_paragraphs"], 3);
        assert_eq!(after["blocks"][0]["text"], "Q4 Summary");
        assert_eq!(after["blocks"][0]["style"], "Heading1");
        assert_eq!(after["blocks"][1]["text"], "Final status is approved.");
        assert_eq!(after["blocks"][2]["rows"][1][1], "99");
        assert_eq!(after["blocks"][3]["text"], "Appendix note.");

        let _ = std::fs::remove_file(&doc_path);
    }

    #[tokio::test]
    async fn docx_preserves_rpr_handles_empty_para_xml_space_and_cleans_tmp() {
        let tmp_dir = std::env::temp_dir().join(format!("axp_cu_docx_edge_{}", std::process::id()));
        std::fs::create_dir_all(&tmp_dir).expect("create temp dir");
        let doc_path = tmp_dir.join("edge.docx");
        let create_script = r#"
import sys, zipfile
doc_xml = '''<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p>
      <w:pPr><w:pStyle w:val="Heading2"/></w:pPr>
      <w:r><w:rPr><w:b/></w:rPr><w:t>Part </w:t></w:r>
      <w:r><w:t>One</w:t></w:r>
    </w:p>
    <w:p><w:pPr><w:pStyle w:val="Normal"/></w:pPr></w:p>
    <w:sectPr/>
  </w:body>
</w:document>'''
with zipfile.ZipFile(sys.argv[1], "w") as zf:
    zf.writestr("word/document.xml", doc_xml)
"#;
        let out = Command::new("python3")
            .arg("-c")
            .arg(create_script)
            .arg(&doc_path)
            .output()
            .expect("create edge docx");
        assert!(out.status.success());

        let path_str = doc_path.to_str().expect("utf-8 path").to_string();
        let shell = LocalPythonShell;

        // Out-of-bounds start_block returns empty blocks cleanly
        let oob_page = inspect_doc(&shell, &path_str, 99, 60, true)
            .await
            .expect("oob page");
        assert_eq!(oob_page["returned_blocks"], 0);
        assert_eq!(oob_page["truncated"], false);

        // Multi-run replace + empty paragraph set with leading/trailing whitespace
        let edits = vec![
            DocEdit::ReplaceText {
                find: "Part One".to_string(),
                replace: "  Updated Title  ".to_string(),
                count: Some(1),
            },
            DocEdit::SetParagraph {
                paragraph_index: 1,
                text: "Filled empty ".to_string(),
                style: None,
            },
        ];
        edit_doc(&shell, &path_str, &edits, Some(false))
            .await
            .expect("edge edits");

        // Verify <w:pPr>, <w:rPr><w:b/></w:rPr>, and xml:space="preserve" in raw XML
        let verify_xml = Command::new("python3")
            .arg("-c")
            .arg(
                r#"
import sys, zipfile
import xml.etree.ElementTree as ET
W = "http://schemas.openxmlformats.org/wordprocessingml/2006/main"
X = "{http://www.w3.org/XML/1998/namespace}space"
with zipfile.ZipFile(sys.argv[1], "r") as zf:
    root = ET.fromstring(zf.read("word/document.xml"))
paras = root.findall(f"./{{{W}}}body/{{{W}}}p")
assert len(paras) == 2
assert paras[0].find(f"{{{W}}}pPr/{{{W}}}pStyle").get(f"{{{W}}}val") == "Heading2"
assert paras[0].find(f"{{{W}}}r/{{{W}}}rPr/{{{W}}}b") is not None
t0 = paras[0].find(f"{{{W}}}r/{{{W}}}t")
assert t0.text == "  Updated Title  " and t0.get(X) == "preserve"
t1 = paras[1].find(f"{{{W}}}r/{{{W}}}t")
assert t1.text == "Filled empty " and t1.get(X) == "preserve"
"#,
            )
            .arg(&doc_path)
            .output()
            .expect("verify xml");
        assert!(
            verify_xml.status.success(),
            "xml verification failed: {}",
            String::from_utf8_lossy(&verify_xml.stderr)
        );

        // Failing edit must clean up any .axp_docx_* temp file
        let bad_edits = vec![DocEdit::SetParagraph {
            paragraph_index: 99,
            text: "Nope".to_string(),
            style: None,
        }];
        assert!(
            edit_doc(&shell, &path_str, &bad_edits, Some(false))
                .await
                .is_err()
        );
        let leftovers: Vec<_> = std::fs::read_dir(&tmp_dir)
            .expect("read dir")
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with(".axp_docx_"))
            .collect();
        assert!(leftovers.is_empty(), "temp file leaked: {leftovers:?}");

        // Direct validation rejects invalid DocEdit before spawning shell
        let empty_find = vec![DocEdit::ReplaceText {
            find: String::new(),
            replace: "x".to_string(),
            count: None,
        }];
        assert!(matches!(
            edit_doc(&shell, &path_str, &empty_find, Some(false)).await,
            Err(CuError::InvalidInput(_))
        ));

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
