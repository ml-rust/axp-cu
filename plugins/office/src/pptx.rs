use axp_cu_core::{CuError, CuResult, ShellExecutor};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::xlsx::run_python_json;

const INSPECT_SLIDES_SCRIPT: &str = r#"
import base64, json, os, re, subprocess, sys, zipfile
import xml.etree.ElementTree as ET

P_NS = "http://schemas.openxmlformats.org/presentationml/2006/main"
A_NS = "http://schemas.openxmlformats.org/drawingml/2006/main"

def extract_rpr_style(rpr):
    if rpr is None:
        return None, None, None, None
    srgb = rpr.find(f"{{{A_NS}}}solidFill/{{{A_NS}}}srgbClr")
    font_color = srgb.get("val") if srgb is not None else None
    font_name = None
    for tag in ("latin", "ea", "cs"):
        el = rpr.find(f"{{{A_NS}}}{tag}")
        if el is not None and el.get("typeface"):
            font_name = el.get("typeface")
            break
    font_size_pt = None
    sz = rpr.get("sz")
    if sz is not None:
        try:
            n = int(sz)
            font_size_pt = (n // 100) if (n % 100 == 0) else (n / 100.0)
        except ValueError:
            pass
    bold = None
    b = rpr.get("b")
    if b in ("1", "true"):
        bold = True
    elif b in ("0", "false"):
        bold = False
    return font_color, font_name, font_size_pt, bold

def extract_para(p_el, p_idx):
    parts = []
    runs = []
    p_color = None
    p_name = None
    p_size = None
    p_bold = None
    for child in p_el:
        if child.tag in (f"{{{A_NS}}}r", f"{{{A_NS}}}fld"):
            t_el = child.find(f"{{{A_NS}}}t")
            r_text = (t_el.text or "") if t_el is not None else ""
            parts.append(r_text)
            c, fn, fs, bd = extract_rpr_style(child.find(f"{{{A_NS}}}rPr"))
            if p_color is None and c is not None:
                p_color = c
            if p_name is None and fn is not None:
                p_name = fn
            if p_size is None and fs is not None:
                p_size = fs
            if p_bold is None and bd is not None:
                p_bold = bd
            runs.append({
                "text": r_text,
                "font_color": c,
                "font_name": fn,
                "font_size_pt": fs,
                "bold": bd,
            })
        elif child.tag == f"{{{A_NS}}}br":
            parts.append("\n")
    for fallback_rpr in (
        p_el.find(f"{{{A_NS}}}pPr/{{{A_NS}}}defRPr"),
        p_el.find(f"{{{A_NS}}}endParaRPr"),
    ):
        if p_color is None or p_name is None or p_size is None or p_bold is None:
            c, fn, fs, bd = extract_rpr_style(fallback_rpr)
            if p_color is None:
                p_color = c
            if p_name is None:
                p_name = fn
            if p_size is None:
                p_size = fs
            if p_bold is None:
                p_bold = bd
    return {
        "paragraph_index": p_idx,
        "text": "".join(parts),
        "font_color": p_color,
        "font_name": p_name,
        "font_size_pt": p_size,
        "bold": p_bold,
        "runs": runs,
    }

payload = json.loads(base64.b64decode(sys.argv[2]).decode("utf-8"))
path = os.path.abspath(payload["path"])
slide_start = max(1, int(payload.get("slide_start", 1)))
slide_limit = max(1, min(200, int(payload.get("slide_limit", 20))))

if not os.path.isfile(path):
    sys.stderr.write(f"presentation not found: {path}\n")
    sys.exit(1)

if not zipfile.is_zipfile(path):
    sys.stderr.write(f"invalid pptx (not a zip archive): {path}\n")
    sys.exit(1)

dirname = os.path.dirname(path) or "."
basename = os.path.basename(path)
lock_path = os.path.join(dirname, f".~lock.{basename}#")
lock_exists = os.path.exists(lock_path)
try:
    pg_rc = subprocess.run(["pgrep", "-f", "soffice.bin"], capture_output=True).returncode
except OSError:
    pg_rc = 1
libreoffice_open = lock_exists or (pg_rc == 0)

with zipfile.ZipFile(path, "r") as zf:
    slide_entries = []
    for name in zf.namelist():
        m = re.fullmatch(r"ppt/slides/slide(\d+)\.xml", name)
        if m:
            slide_entries.append((int(m.group(1)), name))
    slide_entries.sort(key=lambda pair: pair[0])
    if not slide_entries:
        sys.stderr.write("invalid pptx: no ppt/slides/slideN.xml entries\n")
        sys.exit(1)

    total_slides = len(slide_entries)
    start_idx = slide_start - 1
    page_entries = slide_entries[start_idx : start_idx + slide_limit]

    slides_out = []
    for slide_num, part_name in page_entries:
        root = ET.fromstring(zf.read(part_name))
        shapes_out = []
        for sh_idx, sp in enumerate(root.findall(f".//{{{P_NS}}}sp")):
            cnv = sp.find(f"{{{P_NS}}}nvSpPr/{{{P_NS}}}cNvPr")
            sh_name = cnv.get("name") if cnv is not None else None
            tx_body = sp.find(f"{{{P_NS}}}txBody")
            paras = (
                [extract_para(p, p_idx) for p_idx, p in enumerate(tx_body.findall(f"{{{A_NS}}}p"))]
                if tx_body is not None
                else []
            )
            sh_entry = {
                "shape_index": sh_idx,
                "text": "\n".join(p["text"] for p in paras),
                "paragraphs": paras,
            }
            if sh_name:
                sh_entry["name"] = sh_name
            shapes_out.append(sh_entry)
        slides_out.append({
            "slide": slide_num,
            "part": part_name,
            "shapes": shapes_out,
        })

    returned_slides = len(slides_out)
    has_more = (start_idx + returned_slides) < total_slides
    next_slide_start = (slide_start + returned_slides) if has_more else None

print(json.dumps({
    "libreoffice_open": libreoffice_open,
    "total_slides": total_slides,
    "slide_start": slide_start,
    "returned_slides": returned_slides,
    "next_slide_start": next_slide_start,
    "truncated": has_more,
    "slides": slides_out,
}, separators=(",", ":")))
"#;

const EDIT_SLIDES_SCRIPT: &str = r##"
import base64, copy, io, json, os, re, shutil, signal, subprocess, sys, tempfile, time, zipfile
import xml.etree.ElementTree as ET

P_NS = "http://schemas.openxmlformats.org/presentationml/2006/main"
A_NS = "http://schemas.openxmlformats.org/drawingml/2006/main"
R_NS = "http://schemas.openxmlformats.org/officeDocument/2006/relationships"
XML_SPACE = "{http://www.w3.org/XML/1998/namespace}space"

FILL_TAGS = {
    f"{{{A_NS}}}noFill",
    f"{{{A_NS}}}solidFill",
    f"{{{A_NS}}}gradFill",
    f"{{{A_NS}}}blipFill",
    f"{{{A_NS}}}pattFill",
    f"{{{A_NS}}}grpFill",
}
AFTER_LATIN_TAGS = {
    f"{{{A_NS}}}ea",
    f"{{{A_NS}}}cs",
    f"{{{A_NS}}}sym",
    f"{{{A_NS}}}hlinkClick",
    f"{{{A_NS}}}hlinkMouseOver",
    f"{{{A_NS}}}rtl",
    f"{{{A_NS}}}extLst",
}

def register_namespaces_from_bytes(xml_bytes):
    ET.register_namespace("p", P_NS)
    ET.register_namespace("a", A_NS)
    ET.register_namespace("r", R_NS)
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

def set_txbody_text(tx_body, new_text):
    first_ppr = None
    first_rpr = None
    for p in tx_body.findall(f"{{{A_NS}}}p"):
        if first_ppr is None:
            ppr = p.find(f"{{{A_NS}}}pPr")
            if ppr is not None:
                first_ppr = copy.deepcopy(ppr)
        if first_rpr is None:
            for r in p.findall(f"{{{A_NS}}}r"):
                rpr = r.find(f"{{{A_NS}}}rPr")
                if rpr is not None:
                    first_rpr = copy.deepcopy(rpr)
                    break
        if first_ppr is not None and first_rpr is not None:
            break

    for p in list(tx_body.findall(f"{{{A_NS}}}p")):
        tx_body.remove(p)

    for line in new_text.split("\n"):
        p_el = ET.SubElement(tx_body, f"{{{A_NS}}}p")
        if first_ppr is not None:
            p_el.append(copy.deepcopy(first_ppr))
        r_el = ET.SubElement(p_el, f"{{{A_NS}}}r")
        if first_rpr is not None:
            r_el.append(copy.deepcopy(first_rpr))
        t_el = ET.SubElement(r_el, f"{{{A_NS}}}t")
        if line != line.strip():
            t_el.set(XML_SPACE, "preserve")
        t_el.text = line

def apply_rpr_style(rpr, font_color, font_name, font_size_pt, bold):
    if font_color is not None:
        for ch in list(rpr):
            if ch.tag in FILL_TAGS:
                rpr.remove(ch)
        solid = ET.Element(f"{{{A_NS}}}solidFill")
        ET.SubElement(solid, f"{{{A_NS}}}srgbClr", {"val": font_color})
        ins_idx = 1 if len(rpr) > 0 and rpr[0].tag == f"{{{A_NS}}}ln" else 0
        rpr.insert(ins_idx, solid)
    if font_name is not None:
        latin = rpr.find(f"{{{A_NS}}}latin")
        if latin is None:
            latin = ET.Element(f"{{{A_NS}}}latin", {"typeface": font_name})
            ins_idx = len(rpr)
            for idx, ch in enumerate(rpr):
                if ch.tag in AFTER_LATIN_TAGS:
                    ins_idx = idx
                    break
            rpr.insert(ins_idx, latin)
        else:
            latin.set("typeface", font_name)
    if font_size_pt is not None:
        rpr.set("sz", str(int(round(float(font_size_pt) * 100))))
    if bold is not None:
        rpr.set("b", "1" if bold else "0")

payload = json.loads(base64.b64decode(sys.argv[2]).decode("utf-8"))
path = os.path.abspath(payload["path"])
edits = payload["edits"]
reopen = payload.get("reopen")

if not os.path.isfile(path):
    sys.stderr.write(f"presentation not found: {path}\n")
    sys.exit(1)

if not zipfile.is_zipfile(path):
    sys.stderr.write(f"invalid pptx (not a zip archive): {path}\n")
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
if had_lock:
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

fd, tmp_path = tempfile.mkstemp(prefix=".axp_pptx_", suffix=".pptx", dir=dirname)
os.close(fd)
shapes_updated = 0
runs_updated = 0
try:
    with zipfile.ZipFile(path, "r") as zin:
        entries = zin.infolist()
        slide_map = {}
        for info in entries:
            m = re.fullmatch(r"ppt/slides/slide(\d+)\.xml", info.filename)
            if m:
                slide_map[int(m.group(1))] = info.filename
        if not slide_map:
            sys.stderr.write("invalid pptx: no ppt/slides/slideN.xml entries\n")
            sys.exit(1)
        ordered_slides = sorted(slide_map)
        parsed_slides = {}

        def get_slide(num):
            if num not in parsed_slides:
                raw = zin.read(slide_map[num])
                parsed_slides[num] = (raw, ET.fromstring(raw))
            return parsed_slides[num]

        for edit in edits:
            slide_sel = edit["slide"]
            is_all = isinstance(slide_sel, str) and slide_sel.lower() == "all"
            if is_all:
                target_slides = ordered_slides
            else:
                s_num = int(slide_sel)
                if s_num not in slide_map:
                    sys.stderr.write(f"slide {s_num} not found (available: {ordered_slides})\n")
                    sys.exit(1)
                target_slides = [s_num]

            req_shape = edit.get("shape_index")
            new_text = edit.get("text")
            font_color = edit.get("font_color")
            if font_color is not None:
                font_color = font_color.lstrip("#").upper()
            font_name = edit.get("font_name")
            font_size_pt = edit.get("font_size_pt")
            bold = edit.get("bold")
            has_style = any(x is not None for x in (font_color, font_name, font_size_pt, bold))

            for s_num in target_slides:
                _, root = get_slide(s_num)
                shapes = root.findall(f".//{{{P_NS}}}sp")
                if req_shape is not None:
                    sh_idx = int(req_shape)
                    if sh_idx < 0 or sh_idx >= len(shapes):
                        if not is_all:
                            sys.stderr.write(
                                f"shape_index {sh_idx} out of range on slide {s_num} (0..{len(shapes)})\n"
                            )
                            sys.exit(1)
                        continue
                    target_shapes = [shapes[sh_idx]]
                else:
                    target_shapes = shapes

                for sp in target_shapes:
                    tx_body = sp.find(f"{{{P_NS}}}txBody")
                    if tx_body is None:
                        continue
                    touched = False
                    if new_text is not None:
                        set_txbody_text(tx_body, new_text)
                        touched = True
                    if has_style:
                        for p in tx_body.findall(f"{{{A_NS}}}p"):
                            for run in list(p.findall(f"{{{A_NS}}}r")) + list(p.findall(f"{{{A_NS}}}fld")):
                                rpr = run.find(f"{{{A_NS}}}rPr")
                                if rpr is None:
                                    rpr = ET.Element(f"{{{A_NS}}}rPr")
                                    run.insert(0, rpr)
                                apply_rpr_style(rpr, font_color, font_name, font_size_pt, bold)
                                runs_updated += 1
                                touched = True
                    if touched:
                        shapes_updated += 1

        modified_xml = {}
        for s_num, (orig_bytes, root) in parsed_slides.items():
            register_namespaces_from_bytes(orig_bytes)
            modified_xml[slide_map[s_num]] = ET.tostring(
                root, encoding="utf-8", xml_declaration=True
            )

        with zipfile.ZipFile(tmp_path, "w") as zout:
            for info in entries:
                data = modified_xml.get(info.filename)
                if data is None:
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
        "slides_modified": len(modified_xml),
        "shapes_updated": shapes_updated,
        "runs_updated": runs_updated,
    },
    "verification": {
        "verified": after_stat.st_mtime_ns >= before_mtime_ns,
        "before_mtime_ns": before_mtime_ns,
        "after_mtime_ns": after_stat.st_mtime_ns,
        "after_size_bytes": after_stat.st_size,
        "reopened": reopened,
    },
}, separators=(",", ":")))
"##;

/// Target slide selector for a [`SlideEdit`] operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SlideTarget {
    /// 1-based slide number (e.g. `1` for `ppt/slides/slide1.xml`).
    Number(usize),
    /// Keyword `"all"` targeting every slide in the presentation.
    Keyword(String),
}

/// Single presentation edit operation for [`edit_slides`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SlideEdit {
    pub slide: SlideTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shape_index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font_color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font_size_pt: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bold: Option<bool>,
}

fn normalize_hex_color(raw: &str) -> CuResult<String> {
    let hex = raw.strip_prefix('#').unwrap_or(raw);
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(CuError::InvalidInput(format!(
            "`font_color` must be a 6-digit hex RGB string (e.g. \"00A933\"), got {raw:?}"
        )));
    }
    Ok(hex.to_ascii_uppercase())
}

fn validate_and_normalize_slide_edit(edit: &mut SlideEdit) -> CuResult<()> {
    match &mut edit.slide {
        SlideTarget::Number(0) => {
            return Err(CuError::InvalidInput(
                "`slide` must be >= 1 or \"all\"".to_string(),
            ));
        }
        SlideTarget::Keyword(kw) => {
            if !kw.eq_ignore_ascii_case("all") {
                return Err(CuError::InvalidInput(format!(
                    "`slide` keyword must be \"all\", got {kw:?}"
                )));
            }
            *kw = "all".to_string();
        }
        SlideTarget::Number(_) => {}
    }

    if let Some(color) = &edit.font_color {
        edit.font_color = Some(normalize_hex_color(color)?);
    }

    if let Some(name) = &edit.font_name
        && name.trim().is_empty()
    {
        return Err(CuError::InvalidInput(
            "`font_name` must not be empty".to_string(),
        ));
    }

    if let Some(pt) = edit.font_size_pt
        && (!pt.is_finite() || pt <= 0.0 || pt > 4000.0)
    {
        return Err(CuError::InvalidInput(
            "`font_size_pt` must be a positive finite number <= 4000".to_string(),
        ));
    }

    if edit.text.is_none()
        && edit.font_color.is_none()
        && edit.font_name.is_none()
        && edit.font_size_pt.is_none()
        && edit.bold.is_none()
    {
        return Err(CuError::InvalidInput(
            "slide edit must specify at least one of text, font_color, font_name, font_size_pt, or bold"
                .to_string(),
        ));
    }

    Ok(())
}

/// Parses and validates a non-empty array of [`SlideEdit`] operations.
pub fn parse_slide_edits(val: &Value) -> CuResult<Vec<SlideEdit>> {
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
        let mut edit: SlideEdit = serde_json::from_value(item.clone())
            .map_err(|e| CuError::InvalidInput(format!("invalid slide edit: {e}")))?;
        validate_and_normalize_slide_edit(&mut edit)?;
        edits.push(edit);
    }
    Ok(edits)
}

fn build_inspect_slides_payload(path: &str, slide_start: usize, slide_limit: usize) -> Value {
    json!({
        "path": path,
        "slide_start": slide_start.max(1),
        "slide_limit": slide_limit.clamp(1, 200),
    })
}

/// Inspects slides of a `.pptx` presentation via pure-stdlib Python 3.
pub async fn inspect_slides<B: ShellExecutor + ?Sized>(
    backend: &B,
    path: &str,
    slide_start: usize,
    slide_limit: usize,
) -> CuResult<Value> {
    if path.trim().is_empty() {
        return Err(CuError::InvalidInput(
            "`path` must not be empty".to_string(),
        ));
    }
    let payload = build_inspect_slides_payload(path, slide_start, slide_limit);
    run_python_json(
        backend,
        INSPECT_SLIDES_SCRIPT,
        &payload,
        "office inspect slides",
    )
    .await
}

/// Atomically edits slides in a `.pptx` presentation via pure-stdlib Python 3.
pub async fn edit_slides<B: ShellExecutor + ?Sized>(
    backend: &B,
    path: &str,
    edits: &[SlideEdit],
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
    let mut normalized = edits.to_vec();
    for edit in &mut normalized {
        validate_and_normalize_slide_edit(edit)?;
    }

    let payload = json!({
        "path": path,
        "edits": normalized,
        "reopen": reopen,
    });
    run_python_json(backend, EDIT_SLIDES_SCRIPT, &payload, "office edit slides").await
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use std::process::Command;

    use axp_cu_core::{BoxFuture, CuError, CuResult, ExecResult, ShellExecutor};
    use serde_json::{Value, json};

    use super::{
        EDIT_SLIDES_SCRIPT, INSPECT_SLIDES_SCRIPT, SlideEdit, SlideTarget,
        build_inspect_slides_payload, edit_slides, inspect_slides, parse_slide_edits,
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

    fn create_minimal_pptx(path: &std::path::Path) {
        let script = r#"
import sys, zipfile
slide1 = '''<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sld xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"
       xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"
       xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">
  <p:cSld>
    <p:spTree>
      <p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr>
      <p:grpSpPr/>
      <p:sp>
        <p:nvSpPr><p:cNvPr id="2" name="Title 1"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr>
        <p:spPr/>
        <p:txBody>
          <a:bodyPr/><a:lstStyle/>
          <a:p>
            <a:r>
              <a:rPr lang="en-US" sz="2800" b="1">
                <a:solidFill><a:srgbClr val="112233"/></a:solidFill>
                <a:latin typeface="Calibri"/>
              </a:rPr>
              <a:t>Slide One Title</a:t>
            </a:r>
          </a:p>
        </p:txBody>
      </p:sp>
      <p:sp>
        <p:nvSpPr><p:cNvPr id="3" name="Body 1"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr>
        <p:spPr/>
        <p:txBody>
          <a:bodyPr/><a:lstStyle/>
          <a:p>
            <a:r><a:rPr lang="en-US" sz="1800"/><a:t>Bullet A</a:t></a:r>
          </a:p>
        </p:txBody>
      </p:sp>
    </p:spTree>
  </p:cSld>
</p:sld>'''
slide2 = '''<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sld xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"
       xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"
       xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">
  <p:cSld>
    <p:spTree>
      <p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr>
      <p:grpSpPr/>
      <p:sp>
        <p:nvSpPr><p:cNvPr id="2" name="Title 2"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr>
        <p:spPr/>
        <p:txBody>
          <a:bodyPr/><a:lstStyle/>
          <a:p>
            <a:r><a:t>Slide Two Plain</a:t></a:r>
          </a:p>
        </p:txBody>
      </p:sp>
    </p:spTree>
  </p:cSld>
</p:sld>'''
content_types = '''<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="xml" ContentType="application/xml"/>
</Types>'''
theme1 = '''<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<a:theme xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" name="Office Theme"/>'''
with zipfile.ZipFile(sys.argv[1], "w") as zf:
    zf.writestr("[Content_Types].xml", content_types)
    zf.writestr("ppt/theme/theme1.xml", theme1)
    zf.writestr("ppt/slides/slide1.xml", slide1)
    zf.writestr("ppt/slides/slide2.xml", slide2)
"#;
        let out = Command::new("python3")
            .arg("-c")
            .arg(script)
            .arg(path)
            .output()
            .expect("create minimal pptx");
        assert!(
            out.status.success(),
            "failed to create pptx: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn parse_slide_edits_variants_and_validation() {
        let input = json!([
            {
                "slide": "all",
                "font_color": "#00a933"
            },
            {
                "slide": 1,
                "shape_index": 0,
                "text": "Updated Title",
                "font_color": "00A933",
                "font_name": "Arial",
                "font_size_pt": 32.0,
                "bold": true
            }
        ]);
        let parsed = parse_slide_edits(&input).expect("valid slide edits");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].slide, SlideTarget::Keyword("all".to_string()));
        assert_eq!(parsed[0].font_color.as_deref(), Some("00A933"));
        assert_eq!(parsed[1].slide, SlideTarget::Number(1));
        assert_eq!(parsed[1].bold, Some(true));

        for invalid in [
            json!([]),
            json!({}),
            json!([{ "slide": 0, "text": "x" }]),
            json!([{ "slide": "first", "text": "x" }]),
            json!([{ "slide": 1 }]),
            json!([{ "slide": 1, "font_color": "12345" }]),
            json!([{ "slide": 1, "font_color": "GGGGGG" }]),
            json!([{ "slide": 1, "font_name": "   " }]),
            json!([{ "slide": 1, "font_size_pt": 0 }]),
            json!([{ "slide": 1, "font_size_pt": -10.0 }]),
        ] {
            assert!(
                parse_slide_edits(&invalid).is_err(),
                "expected error for {invalid}"
            );
        }
    }

    #[test]
    fn script_commands_stay_under_8000_bytes() {
        let inspect_payload = build_inspect_slides_payload("/tmp/sample.pptx", 0, 999);
        assert_eq!(inspect_payload["slide_start"], 1);
        assert_eq!(inspect_payload["slide_limit"], 200);

        let inspect_cmd = build_python_command(INSPECT_SLIDES_SCRIPT, &inspect_payload)
            .expect("build inspect slides command");
        assert!(
            inspect_cmd.len() < 8000,
            "INSPECT_SLIDES_SCRIPT command length {} >= 8000",
            inspect_cmd.len()
        );

        let edit_payload = json!({
            "path": "/tmp/sample.pptx",
            "edits": [
                {
                    "slide": "all",
                    "font_color": "00A933"
                },
                {
                    "slide": 1,
                    "shape_index": 0,
                    "text": "Q4 Review",
                    "font_name": "Inter",
                    "font_size_pt": 24.0,
                    "bold": true
                }
            ],
            "reopen": false
        });
        let edit_cmd = build_python_command(EDIT_SLIDES_SCRIPT, &edit_payload)
            .expect("build edit slides command");
        assert!(
            edit_cmd.len() < 8000,
            "EDIT_SLIDES_SCRIPT command length {} >= 8000",
            edit_cmd.len()
        );
    }

    #[test]
    fn python_scripts_compile_cleanly() {
        for (name, script) in [
            ("INSPECT_SLIDES_SCRIPT", INSPECT_SLIDES_SCRIPT),
            ("EDIT_SLIDES_SCRIPT", EDIT_SLIDES_SCRIPT),
        ] {
            let mut child = Command::new("python3")
                .arg("-c")
                .arg("import sys; compile(sys.stdin.read(), '<pptx>', 'exec')")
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
    async fn inspect_and_edit_pptx_round_trip_and_xml_verification() {
        let tmp_dir = std::env::temp_dir().join(format!("axp_cu_pptx_test_{}", std::process::id()));
        std::fs::create_dir_all(&tmp_dir).expect("create temp dir");
        let pptx_path = tmp_dir.join("deck.pptx");
        create_minimal_pptx(&pptx_path);
        let path_str = pptx_path.to_str().expect("utf-8 path").to_string();
        let shell = LocalPythonShell;

        // Inspect page 1 of 2
        let page1 = inspect_slides(&shell, &path_str, 1, 1)
            .await
            .expect("inspect slide 1");
        assert_eq!(page1["total_slides"], 2);
        assert_eq!(page1["returned_slides"], 1);
        assert_eq!(page1["truncated"], true);
        assert_eq!(page1["next_slide_start"], 2);
        assert_eq!(page1["slides"][0]["slide"], 1);
        assert_eq!(page1["slides"][0]["shapes"][0]["shape_index"], 0);
        assert_eq!(page1["slides"][0]["shapes"][0]["text"], "Slide One Title");
        assert_eq!(
            page1["slides"][0]["shapes"][0]["paragraphs"][0]["font_color"],
            "112233"
        );
        assert_eq!(
            page1["slides"][0]["shapes"][0]["paragraphs"][0]["font_name"],
            "Calibri"
        );
        assert_eq!(
            page1["slides"][0]["shapes"][0]["paragraphs"][0]["font_size_pt"],
            28
        );

        // Batch edit: set font_color "00A933" on all slides, and update slide 1 shape 0 text/font
        let edits = vec![
            SlideEdit {
                slide: SlideTarget::Keyword("all".to_string()),
                shape_index: None,
                text: None,
                font_color: Some("00A933".to_string()),
                font_name: None,
                font_size_pt: None,
                bold: None,
            },
            SlideEdit {
                slide: SlideTarget::Number(1),
                shape_index: Some(0),
                text: Some("Updated Slide One".to_string()),
                font_color: None,
                font_name: Some("Arial".to_string()),
                font_size_pt: Some(36.0),
                bold: Some(false),
            },
        ];
        let edited: Value = edit_slides(&shell, &path_str, &edits, Some(false))
            .await
            .expect("edit pptx slides");
        assert_eq!(edited["ok"], true);
        assert_eq!(edited["result"]["edits_applied"], 2);
        assert_eq!(edited["result"]["slides_modified"], 2);
        assert_eq!(edited["verification"]["verified"], true);

        // Re-inspect all slides
        let after = inspect_slides(&shell, &path_str, 1, 20)
            .await
            .expect("re-inspect all slides");
        assert_eq!(after["total_slides"], 2);
        assert_eq!(after["truncated"], false);
        assert_eq!(after["slides"][0]["shapes"][0]["text"], "Updated Slide One");
        assert_eq!(
            after["slides"][0]["shapes"][0]["paragraphs"][0]["font_color"],
            "00A933"
        );
        assert_eq!(
            after["slides"][0]["shapes"][0]["paragraphs"][0]["font_name"],
            "Arial"
        );
        assert_eq!(
            after["slides"][0]["shapes"][0]["paragraphs"][0]["font_size_pt"],
            36
        );
        assert_eq!(
            after["slides"][0]["shapes"][0]["paragraphs"][0]["bold"],
            false
        );
        assert_eq!(
            after["slides"][0]["shapes"][1]["paragraphs"][0]["font_color"],
            "00A933"
        );
        assert_eq!(
            after["slides"][1]["shapes"][0]["paragraphs"][0]["font_color"],
            "00A933"
        );

        // Verify raw saved XML inside the zip has val="00A933" and preserved non-slide entries
        let verify_xml = Command::new("python3")
            .arg("-c")
            .arg(
                r#"
import sys, zipfile
import xml.etree.ElementTree as ET
A = "http://schemas.openxmlformats.org/drawingml/2006/main"
with zipfile.ZipFile(sys.argv[1], "r") as zf:
    assert "ppt/theme/theme1.xml" in zf.namelist()
    theme_bytes = zf.read("ppt/theme/theme1.xml").decode("utf-8")
    assert 'name="Office Theme"' in theme_bytes
    for part in ("ppt/slides/slide1.xml", "ppt/slides/slide2.xml"):
        raw = zf.read(part).decode("utf-8")
        assert 'val="00A933"' in raw, f"missing val=\"00A933\" in {part}: {raw}"
        root = ET.fromstring(raw.encode("utf-8"))
        srgbs = root.findall(f".//{{{A}}}r/{{{A}}}rPr/{{{A}}}solidFill/{{{A}}}srgbClr")
        assert srgbs and all(el.get("val") == "00A933" for el in srgbs)
"#,
            )
            .arg(&pptx_path)
            .output()
            .expect("verify pptx xml");
        assert!(
            verify_xml.status.success(),
            "xml verification failed: {}",
            String::from_utf8_lossy(&verify_xml.stderr)
        );

        // Error case cleans up temp files
        let bad = vec![SlideEdit {
            slide: SlideTarget::Number(99),
            shape_index: None,
            text: Some("Nope".to_string()),
            font_color: None,
            font_name: None,
            font_size_pt: None,
            bold: None,
        }];
        assert!(
            edit_slides(&shell, &path_str, &bad, Some(false))
                .await
                .is_err()
        );
        let leftovers: Vec<_> = std::fs::read_dir(&tmp_dir)
            .expect("read dir")
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with(".axp_pptx_"))
            .collect();
        assert!(leftovers.is_empty(), "temp file leaked: {leftovers:?}");

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn edit_script_only_kills_soffice_when_had_lock() {
        assert!(EDIT_SLIDES_SCRIPT.contains("if had_lock:"));
        assert!(!EDIT_SLIDES_SCRIPT.contains("if had_lock or lo_pids:"));
    }
}
