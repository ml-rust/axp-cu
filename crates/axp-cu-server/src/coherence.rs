use std::io::Write as _;

use axp_cu_core::{
    CoherenceVerification, CuError, CuResult, MAX_POSTCONDITION_OUTPUT_BYTES, PostconditionReport,
    PostconditionSpec, ResourceOwner, ResourceState, ShellExecutor, recommend_sync_strategy,
};
use base64::Engine as _;
use flate2::{Compression, write::ZlibEncoder};
use serde::Deserialize;
use serde_json::{Value, json};

const PY_INSPECT_HELPER: &str = r#"
import base64, json, os, shutil, signal, subprocess, sys, tempfile, time

def inspect_resource_raw(target_path):
    abs_path = os.path.abspath(target_path)
    real_path = os.path.realpath(abs_path)
    dirname = os.path.dirname(abs_path) or "."
    basename = os.path.basename(abs_path)

    exists = os.path.exists(abs_path)
    size_bytes = 0
    mtime_ns = 0
    if exists:
        try:
            st = os.stat(abs_path)
            size_bytes = int(st.st_size)
            mtime_ns = int(st.st_mtime_ns)
        except OSError:
            exists = False

    lo_lock = os.path.join(dirname, f".~lock.{basename}#")
    swp_lock = os.path.join(dirname, f".{basename}.swp")
    dot_lock = os.path.join(dirname, f"{basename}.lock")
    lock_candidates = [lo_lock, swp_lock, dot_lock]
    lock_files = [p for p in lock_candidates if os.path.lexists(p)]
    lock_set = set(lock_files)
    lock_real_set = {os.path.realpath(p) for p in lock_files}

    target_paths = {abs_path, real_path}
    chrome_apps = {
        "chrome",
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
    }
    path_segments = set(abs_path.split(os.sep) + real_path.split(os.sep))
    is_chrome_config = bool(path_segments & {"google-chrome", "chromium"})
    self_pid = os.getpid()
    owners_map = {}

    try:
        proc_entries = os.listdir("/proc")
    except OSError:
        proc_entries = []

    for entry in proc_entries:
        if not entry.isdigit():
            continue
        pid = int(entry)
        if pid == self_pid:
            continue

        try:
            with open(f"/proc/{pid}/cmdline", "rb") as f:
                raw_cmd = f.read()
        except OSError:
            continue

        parts = [p.decode("utf-8", "replace") for p in raw_cmd.split(b"\x00") if p]
        app = os.path.basename(parts[0]) if parts else ""
        if not app:
            try:
                with open(f"/proc/{pid}/comm", "r", encoding="utf-8", errors="replace") as f:
                    app = f.read().strip()
            except OSError:
                app = ""
        if not app:
            continue

        matched_file = False
        matched_lock = None
        fd_dir = f"/proc/{pid}/fd"
        try:
            fds = os.listdir(fd_dir)
        except OSError:
            fds = []

        for fd_name in fds:
            try:
                link = os.readlink(os.path.join(fd_dir, fd_name))
            except OSError:
                continue
            clean_link = link[:-10] if link.endswith(" (deleted)") else link
            if clean_link in target_paths:
                matched_file = True
            elif clean_link in lock_set or clean_link in lock_real_set:
                matched_file = True
                matched_lock = clean_link

        if not matched_file and app.lower() == "soffice.bin":
            if lo_lock in lock_set:
                matched_file = True
                matched_lock = lo_lock
            else:
                for arg in parts[1:]:
                    if arg.startswith("-"):
                        continue
                    if os.path.isabs(arg):
                        cand = arg
                    else:
                        try:
                            proc_cwd = os.readlink(f"/proc/{pid}/cwd")
                            cand = os.path.join(proc_cwd, arg)
                        except OSError:
                            cand = arg
                    if cand in target_paths or os.path.realpath(cand) in target_paths:
                        matched_file = True
                        break

        app_low = app.lower()
        if not matched_file and app_low in chrome_apps:
            is_helper = any(arg.startswith("--type=") for arg in parts[1:])
            if not is_helper:
                if is_chrome_config:
                    matched_file = True
                else:
                    for idx, arg in enumerate(parts[1:], start=1):
                        udd = None
                        if arg.startswith("--user-data-dir="):
                            udd = arg.split("=", 1)[1]
                        elif arg == "--user-data-dir" and idx + 1 < len(parts):
                            udd = parts[idx + 1]
                        if udd:
                            udd_real = os.path.realpath(udd)
                            if real_path == udd_real or real_path.startswith(udd_real + os.sep):
                                matched_file = True
                                break

        if matched_file:
            if matched_lock is None and app_low == "soffice.bin" and lo_lock in lock_set:
                matched_lock = lo_lock
            owners_map[pid] = {
                "pid": pid,
                "app": app,
                "lock_file": matched_lock,
                "cmdline": parts,
            }

    owners = [owners_map[p] for p in sorted(owners_map)]
    return {
        "path": abs_path,
        "exists": exists,
        "size_bytes": size_bytes,
        "mtime_ns": mtime_ns,
        "owners": owners,
        "lock_files": lock_files,
    }
"#;

const INSPECT_RESOURCE_BODY: &str = r#"
payload = json.loads(base64.b64decode(sys.argv[2]).decode("utf-8"))
print(json.dumps(inspect_resource_raw(payload["path"])))
"#;

const TX_SCRIPT_BODY: &str = r#"
def is_known_app(app):
    low = app.strip().lower()
    return (
        low in (
            "soffice.bin",
            "gimp",
            "code",
            "gedit",
            "evince",
            "chrome",
            "chromium",
            "chromium-browser",
            "google-chrome",
            "google-chrome-stable",
        )
        or low.startswith("gimp-")
    )

def is_pid_alive(pid):
    stat_path = f"/proc/{pid}/stat"
    if not os.path.exists(stat_path):
        return False
    try:
        with open(stat_path, "r", encoding="utf-8", errors="replace") as f:
            data = f.read()
        rparen = data.rfind(")")
        if rparen != -1 and len(data) > rparen + 2:
            if data[rparen + 2] in ("Z", "X"):
                return False
        return True
    except OSError:
        return False

def pick_reopen_cmd(path, owners):
    for owner in owners:
        low = owner.get("app", "").strip().lower()
        cmdline = [c for c in owner.get("cmdline", []) if isinstance(c, str) and c]
        if cmdline:
            if low == "soffice.bin":
                if "--norestore" not in cmdline:
                    cmdline.insert(1, "--norestore")
                return cmdline, True
            return cmdline, False
        if low == "soffice.bin":
            return ["libreoffice", "--norestore", path], True
        if low == "gimp" or low.startswith("gimp-"):
            return ["gimp", path], False
        if low == "code":
            return ["code", path], False
        if low == "gedit":
            return ["gedit", path], False
        if low == "evince":
            return ["evince", path], False
        if low in ("chrome", "chromium", "chromium-browser", "google-chrome", "google-chrome-stable"):
            return [low], False

    ext = os.path.splitext(path)[1].lower()
    if ext in (".xlsx", ".xls", ".ods", ".docx", ".doc", ".odt", ".pptx", ".ppt", ".odp", ".csv"):
        return ["libreoffice", "--norestore", path], True
    if ext in (".xcf", ".png", ".jpg", ".jpeg", ".bmp", ".webp"):
        return ["gimp", path], False
    if ext == ".pdf":
        return ["evince", path], False
    return ["xdg-open", path], False

def trunc_utf8(val, limit):
    if val is None:
        return ""
    raw = val.encode("utf-8", "replace") if isinstance(val, str) else bytes(val)
    if len(raw) <= limit:
        return raw.decode("utf-8", "replace")
    return raw[:limit].decode("utf-8", "ignore")

def run_probe(cmd, timeout_s):
    popen_kwargs = {
        "shell": True,
        "stdout": subprocess.PIPE,
        "stderr": subprocess.PIPE,
    }
    if os.name != "nt":
        popen_kwargs["start_new_session"] = True
    proc = subprocess.Popen(cmd, **popen_kwargs)
    try:
        out, err = proc.communicate(timeout=timeout_s)
        return proc.returncode, out, err, False
    except subprocess.TimeoutExpired:
        if os.name != "nt":
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except OSError:
                pass
        else:
            try:
                proc.kill()
            except OSError:
                pass
        out, err = proc.communicate()
        return None, out, err, True

tx = json.loads(base64.b64decode(sys.argv[2]).decode("utf-8"))
raw_path = tx.get("path")
path = os.path.abspath(raw_path) if raw_path is not None else None
before_mtime_ns = int(tx.get("before_mtime_ns", 0))
owners = tx.get("owners", [])
lock_files = tx.get("lock_files", [])
shell_command = tx.get("shell_command")
edit_body = tx.get("edit_body")
user_payload = tx.get("payload")
reopen_opt = tx.get("reopen")
recalc_save = bool(tx.get("recalc_save", False))
post_spec = tx.get("postcondition") or {}
max_out_bytes = int(tx.get("max_output_bytes", 4096))

# Step 3: Close known owning desktop apps cleanly (SIGTERM + up to 5s wait for lock release).
known_pids = (
    sorted({int(o["pid"]) for o in owners if is_known_app(o.get("app", ""))})
    if path is not None
    else []
)
if known_pids:
    for pid in known_pids:
        try:
            os.kill(pid, signal.SIGTERM)
        except ProcessLookupError:
            pass
        except PermissionError as exc:
            sys.stderr.write(f"permission denied closing pid {pid}: {exc}\n")
            sys.exit(1)

    deadline = time.monotonic() + 5.0
    while time.monotonic() < deadline:
        alive_pids = [pid for pid in known_pids if is_pid_alive(pid)]
        active_locks = [lf for lf in lock_files if os.path.lexists(lf)]
        if not alive_pids and not active_locks:
            break
        if not alive_pids and active_locks:
            for lf in active_locks:
                try:
                    os.remove(lf)
                except OSError:
                    pass
            if not any(os.path.lexists(lf) for lf in lock_files):
                break
        time.sleep(0.1)
    else:
        still_alive = [pid for pid in known_pids if is_pid_alive(pid)]
        if still_alive:
            sys.stderr.write(f"timed out waiting for owning processes {still_alive} to exit\n")
            sys.exit(1)
        for lf in lock_files:
            if os.path.lexists(lf):
                try:
                    os.remove(lf)
                except OSError as exc:
                    sys.stderr.write(f"timed out waiting for lock release {lf}: {exc}\n")
                    sys.exit(1)

# Step 4: Execute either a shell command or an atomic temp-file + os.replace edit.
dirname = None
if path is not None:
    dirname = os.path.dirname(path) or "."
    os.makedirs(dirname, exist_ok=True)

if shell_command is not None:
    res_cmd = subprocess.run(
        shell_command,
        shell=True,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    if res_cmd.returncode != 0:
        detail = res_cmd.stderr.strip() or res_cmd.stdout.strip()
        sys.stderr.write(f"shell command failed (exit {res_cmd.returncode}): {detail}\n")
        sys.exit(1)
    edit_result = {
        "returncode": res_cmd.returncode,
        "stdout": res_cmd.stdout,
        "stderr": res_cmd.stderr,
    }
else:
    fd, tmp_path = tempfile.mkstemp(dir=dirname, prefix=".axp_tx_", suffix=".tmp")
    os.close(fd)
    if os.path.exists(path):
        try:
            shutil.copymode(path, tmp_path)
        except OSError:
            pass
    try:
        os.utime(tmp_path, (0, 0))
    except OSError:
        pass

    edit_ns = {
        "path": path,
        "tmp_path": tmp_path,
        "payload": user_payload,
        "result": {},
    }

    try:
        exec(compile(edit_body, "<coherence_tx_edit>", "exec"), edit_ns)
        if os.path.exists(tmp_path):
            st_tmp = os.stat(tmp_path)
            if st_tmp.st_size > 0 or st_tmp.st_mtime_ns != 0:
                os.replace(tmp_path, path)
            else:
                os.remove(tmp_path)
    except BaseException as exc:
        if os.path.exists(tmp_path):
            try:
                os.remove(tmp_path)
            except OSError:
                pass
        if isinstance(exc, SystemExit):
            raise
        sys.stderr.write(f"edit transaction failed: {exc}\n")
        sys.exit(1)

    edit_result = edit_ns.get("result", {})

# Step 5: Reopen app if requested/owned, and optionally send Ctrl+S for formula recalc.
should_reopen = False if path is None else ((len(owners) > 0) if reopen_opt is None else bool(reopen_opt))
reopened = False
recalc_saved = False
notes_parts = []

if should_reopen:
    cmd, is_libreoffice = pick_reopen_cmd(path, owners)
    env = os.environ.copy()
    env.setdefault("DISPLAY", ":0")
    try:
        proc = subprocess.Popen(
            cmd,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            start_new_session=True,
        )
    except OSError as exc:
        sys.stderr.write(f"failed to reopen with {cmd[0]}: {exc}\n")
        sys.exit(1)

    lo_lock = os.path.join(dirname, f".~lock.{os.path.basename(path)}#")
    deadline = time.monotonic() + 5.0
    while time.monotonic() < deadline:
        if (is_libreoffice and os.path.lexists(lo_lock)) or proc.poll() is not None:
            break
        time.sleep(0.1)
    time.sleep(0.8)

    rc = proc.poll()
    reopened = (rc is None) or (rc == 0)
    notes_parts.append(f"reopened via {cmd[0]}" if reopened else f"reopen {cmd[0]} exited {rc}")

    if recalc_save and shutil.which("xdotool"):
        res_save = subprocess.run(["xdotool", "key", "ctrl+s"], env=env, capture_output=True)
        recalc_saved = res_save.returncode == 0
        time.sleep(0.5)
        notes_parts.append("recalc ctrl+s saved" if recalc_saved else "recalc ctrl+s failed")
    elif recalc_save:
        notes_parts.append("xdotool unavailable for recalc ctrl+s")

# Step 6: Post-action persistence check + fresh resource inspection.
if path is None:
    persisted = True
    verification_obj = None
    post_raw = None
else:
    post_exists = os.path.exists(path)
    is_file = os.path.isfile(path)
    after_size_bytes = 0
    after_mtime_ns = 0
    readable = False
    read_err = None

    if post_exists:
        try:
            st_post = os.stat(path)
            after_size_bytes = int(st_post.st_size)
            after_mtime_ns = int(st_post.st_mtime_ns)
            if is_file:
                with open(path, "rb") as f:
                    f.read(4096)
            readable = True
        except OSError as exc:
            read_err = str(exc)

    if not post_exists:
        notes_parts.insert(0, "file missing after edit")
        disk_verified = False
    elif not readable:
        notes_parts.insert(0, f"file unreadable after edit: {read_err}")
        disk_verified = False
    else:
        kind = "file" if is_file else "path"
        if after_mtime_ns > before_mtime_ns:
            notes_parts.insert(0, f"{kind} readable; mtime updated")
            disk_verified = True
        elif before_mtime_ns > 0 and after_mtime_ns >= before_mtime_ns:
            notes_parts.insert(0, f"{kind} readable; mtime unchanged")
            disk_verified = True
        else:
            notes_parts.insert(0, f"{kind} readable; mtime regressed")
            disk_verified = False

    persisted = disk_verified
    verification_obj = {
        "verified": disk_verified,
        "before_mtime_ns": before_mtime_ns,
        "after_mtime_ns": after_mtime_ns,
        "after_size_bytes": after_size_bytes,
        "reopened": reopened,
        "notes": "; ".join(notes_parts),
    }
    post_raw = inspect_resource_raw(path)

# Step 7: App-agnostic postcondition polling under a single monotonic deadline.
readiness_cmd = post_spec.get("readiness_command")
verify_cmd = post_spec.get("verify_command")
timeout_s = float(post_spec.get("timeout_ms", 5000)) / 1000.0
poll_s = float(post_spec.get("poll_interval_ms", 200)) / 1000.0

probe_start = time.monotonic()
probe_deadline = probe_start + timeout_s
attempts = 0
verify_exit_code = None
verify_stdout = ""
verify_stderr = ""

if readiness_cmd is not None:
    effective = False
    while True:
        rem = probe_deadline - time.monotonic()
        if attempts > 0 and rem <= 0:
            break
        attempts += 1
        rc, _, _, timed_out = run_probe(readiness_cmd, max(0.001, rem))
        if timed_out:
            break
        if rc == 0:
            effective = True
            break
        rem = probe_deadline - time.monotonic()
        if rem <= 0:
            break
        time.sleep(min(poll_s, rem))
else:
    effective = (persisted and reopened) if should_reopen else persisted

verified = False
if verify_cmd is not None and effective:
    verify_ran = False
    while True:
        rem = probe_deadline - time.monotonic()
        if attempts > 0 and rem <= 0:
            if not verify_ran:
                verify_stderr = "postcondition deadline exhausted before verify command"
            break
        verify_ran = True
        attempts += 1
        rc, out_b, err_b, timed_out = run_probe(verify_cmd, max(0.001, rem))
        if timed_out:
            if verify_exit_code is None:
                verify_stdout = trunc_utf8(out_b, max_out_bytes)
                err_text = trunc_utf8(err_b, max_out_bytes)
                verify_stderr = err_text if err_text else "verify command timed out"
            break
        verify_exit_code = int(rc)
        verify_stdout = trunc_utf8(out_b, max_out_bytes)
        verify_stderr = trunc_utf8(err_b, max_out_bytes)
        if rc == 0:
            verified = True
            break
        rem = probe_deadline - time.monotonic()
        if rem <= 0:
            break
        time.sleep(min(poll_s, rem))

elapsed_ms = (
    int((time.monotonic() - probe_start) * 1000)
    if (readiness_cmd is not None or verify_cmd is not None)
    else 0
)
if not persisted:
    reached_stage = "applied"
elif not effective:
    reached_stage = "persisted"
elif not verified:
    reached_stage = "effective"
else:
    reached_stage = "verified"

print(json.dumps({
    "result": edit_result,
    "verification": verification_obj,
    "raw_state": post_raw,
    "postcondition": {
        "reached_stage": reached_stage,
        "applied": True,
        "persisted": persisted,
        "effective": effective,
        "verified": verified,
        "verify_exit_code": verify_exit_code,
        "verify_stdout": verify_stdout,
        "verify_stderr": verify_stderr,
        "attempts": attempts,
        "elapsed_ms": elapsed_ms,
    },
}))
"#;

#[derive(Debug, Deserialize)]
struct RawInspectOutput {
    path: String,
    exists: bool,
    size_bytes: u64,
    mtime_ns: u64,
    owners: Vec<ResourceOwner>,
    lock_files: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct TxScriptOutput {
    result: Value,
    verification: Option<CoherenceVerification>,
    raw_state: Option<RawInspectOutput>,
    #[serde(default)]
    postcondition: Option<PostconditionReport>,
}

impl RawInspectOutput {
    fn into_resource_state(self) -> ResourceState {
        let (recommended_strategy, fallback_to_visual) =
            recommend_sync_strategy(&self.owners, &self.lock_files);
        let dirty_likely = !self.owners.is_empty() || !self.lock_files.is_empty();
        ResourceState {
            path: self.path,
            exists: self.exists,
            size_bytes: self.size_bytes,
            mtime_ns: self.mtime_ns,
            owners: self.owners,
            lock_files: self.lock_files,
            dirty_likely,
            recommended_strategy,
            fallback_to_visual,
        }
    }
}

pub(crate) fn build_python_command(script: &str, payload: &Value) -> CuResult<String> {
    let payload_json = serde_json::to_vec(payload)
        .map_err(|e| CuError::InvalidInput(format!("failed to serialize payload: {e}")))?;
    let payload_b64 = base64::engine::general_purpose::STANDARD.encode(payload_json);
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::best());
    encoder
        .write_all(script.as_bytes())
        .map_err(|e| CuError::Backend(format!("failed to compress script: {e}")))?;
    let compressed = encoder
        .finish()
        .map_err(|e| CuError::Backend(format!("failed to finish script compression: {e}")))?;
    let script_b64 = base64::engine::general_purpose::STANDARD.encode(compressed);
    Ok(format!(
        "python3 -c 'import base64,sys,zlib; exec(zlib.decompress(base64.b64decode(sys.argv[1])).decode())' {script_b64} {payload_b64}"
    ))
}

pub(crate) async fn run_python_json<B: ShellExecutor>(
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

/// Inspects a guest filesystem resource: existence, size, mtime, lock files,
/// open `/proc/*/fd` handles + `/proc/*/cmdline` owners, and sync strategy.
pub async fn inspect_resource<B: ShellExecutor>(
    backend: &B,
    path: &str,
) -> CuResult<ResourceState> {
    if path.trim().is_empty() {
        return Err(CuError::InvalidInput(
            "resource `path` must not be empty".to_string(),
        ));
    }
    let script = format!("{PY_INSPECT_HELPER}\n{INSPECT_RESOURCE_BODY}");
    let payload = json!({ "path": path });
    let val = run_python_json(backend, &script, &payload, "coherence inspect").await?;
    let raw: RawInspectOutput = serde_json::from_value(val)
        .map_err(|e| CuError::Protocol(format!("invalid ResourceState payload: {e}")))?;
    Ok(raw.into_resource_state())
}

/// Coordinates a coherent file edit transaction in the guest VM:
/// inspects state, guards against unknown live owners, closes known apps,
/// performs an atomic temp-file + `os.replace` edit, optionally reopens and
/// triggers Ctrl+S recalculation, and verifies post-edit disk state.
#[cfg(test)]
pub async fn run_coherent_file_tx<B: ShellExecutor>(
    backend: &B,
    path: &str,
    python_edit_body: &str,
    payload_json: &Value,
    reopen: Option<bool>,
    recalc_save: bool,
) -> CuResult<Value> {
    if path.trim().is_empty() {
        return Err(CuError::InvalidInput(
            "resource `path` must not be empty".to_string(),
        ));
    }
    if python_edit_body.trim().is_empty() {
        return Err(CuError::InvalidInput(
            "`python_edit_body` must not be empty".to_string(),
        ));
    }

    let pre_state = inspect_resource(backend, path).await?;
    if pre_state.fallback_to_visual && reopen != Some(false) {
        return Ok(json!({
            "ok": false,
            "fallback_to_visual": true,
            "state": pre_state,
        }));
    }

    let tx_script = format!("{PY_INSPECT_HELPER}\n{TX_SCRIPT_BODY}");
    let tx_payload = json!({
        "path": pre_state.path,
        "before_mtime_ns": pre_state.mtime_ns,
        "owners": pre_state.owners,
        "lock_files": pre_state.lock_files,
        "edit_body": python_edit_body,
        "payload": payload_json,
        "reopen": reopen,
        "recalc_save": recalc_save,
    });
    let val = run_python_json(backend, &tx_script, &tx_payload, "coherence tx").await?;
    let tx_out: TxScriptOutput = serde_json::from_value(val)
        .map_err(|e| CuError::Protocol(format!("invalid coherence tx output: {e}")))?;
    let post_state = tx_out
        .raw_state
        .map(RawInspectOutput::into_resource_state)
        .ok_or_else(|| CuError::Protocol("missing raw_state in coherence tx output".to_string()))?;
    let verification = tx_out.verification.ok_or_else(|| {
        CuError::Protocol("missing verification in coherence tx output".to_string())
    })?;

    Ok(json!({
        "ok": true,
        "result": tx_out.result,
        "verification": verification,
        "state": post_state,
    }))
}

/// Coordinates a coherent shell mutation with optional resource lifecycle
/// management and 4-stage postcondition verification
/// (`applied` -> `persisted` -> `effective` -> `verified`).
///
/// When `path` is `Some`, inspects resource state, guards against unknown live
/// owners, closes known apps, runs `command`, optionally reopens with preserved
/// `cmdline`, and checks post-action disk persistence before running optional
/// `postcondition` probes. When `path` is `None`, skips resource inspection and
/// close/reopen lifecycle (`persisted = true`, `verification: null`, `state: null`).
pub async fn execute_coherently<B: ShellExecutor>(
    backend: &B,
    path: Option<&str>,
    command: &str,
    reopen: Option<bool>,
    postcondition: Option<&PostconditionSpec>,
) -> CuResult<Value> {
    if command.trim().is_empty() {
        return Err(CuError::InvalidInput(
            "`command` must not be empty".to_string(),
        ));
    }
    if let Some(target_path) = path {
        if target_path.trim().is_empty() {
            return Err(CuError::InvalidInput(
                "resource `path` must not be empty".to_string(),
            ));
        }
    } else if reopen == Some(true) {
        return Err(CuError::InvalidInput(
            "`reopen: true` requires a resource `path`".to_string(),
        ));
    }
    if let Some(spec) = postcondition {
        spec.validate()?;
    }

    let (tx_path, before_mtime_ns, owners, lock_files) = if let Some(target_path) = path {
        let pre_state = inspect_resource(backend, target_path).await?;
        if pre_state.fallback_to_visual && reopen != Some(false) {
            return Ok(json!({
                "ok": false,
                "fallback_to_visual": true,
                "state": pre_state,
            }));
        }
        (
            Some(pre_state.path),
            pre_state.mtime_ns,
            pre_state.owners,
            pre_state.lock_files,
        )
    } else {
        (None, 0, Vec::new(), Vec::new())
    };

    let tx_script = format!("{PY_INSPECT_HELPER}\n{TX_SCRIPT_BODY}");
    let tx_payload = json!({
        "path": tx_path,
        "before_mtime_ns": before_mtime_ns,
        "owners": owners,
        "lock_files": lock_files,
        "shell_command": command,
        "payload": Value::Null,
        "reopen": reopen,
        "recalc_save": false,
        "postcondition": postcondition,
        "max_output_bytes": MAX_POSTCONDITION_OUTPUT_BYTES,
    });
    let val = run_python_json(backend, &tx_script, &tx_payload, "coherence shell").await?;
    let tx_out: TxScriptOutput = serde_json::from_value(val)
        .map_err(|e| CuError::Protocol(format!("invalid coherence shell output: {e}")))?;
    let post_state = tx_out.raw_state.map(RawInspectOutput::into_resource_state);

    let readiness_requested = postcondition
        .and_then(|spec| spec.readiness_command.as_ref())
        .is_some();
    let verify_requested = postcondition
        .and_then(|spec| spec.verify_command.as_ref())
        .is_some();

    let report = match tx_out.postcondition {
        Some(mut r) => {
            r.reached_stage =
                PostconditionReport::compute_reached_stage(r.persisted, r.effective, r.verified);
            r
        }
        None => {
            if readiness_requested || verify_requested {
                return Err(CuError::Protocol(
                    "missing postcondition report in coherence shell output".to_string(),
                ));
            }
            let persisted = tx_out.verification.as_ref().is_none_or(|v| v.verified);
            let effective = persisted
                && tx_out
                    .verification
                    .as_ref()
                    .is_none_or(|v| reopen != Some(true) || v.reopened);
            PostconditionReport {
                reached_stage: PostconditionReport::compute_reached_stage(
                    persisted, effective, false,
                ),
                applied: true,
                persisted,
                effective,
                verified: false,
                verify_exit_code: None,
                verify_stdout: String::new(),
                verify_stderr: String::new(),
                attempts: 0,
                elapsed_ms: 0,
            }
        }
    };

    let ok = (!readiness_requested || report.effective) && (!verify_requested || report.verified);

    Ok(json!({
        "ok": ok,
        "result": tx_out.result,
        "verification": tx_out.verification,
        "state": post_state,
        "postcondition": report,
    }))
}

/// Coordinates a coherent shell command against a file resource:
/// inspects state, guards against unknown live owners, closes known apps
/// (recording their `cmdline`), runs `command` via `subprocess.run(command, shell=True)`,
/// reopens with preserved `cmdline`, and verifies post-action disk state.
#[cfg(test)]
pub async fn run_coherent_shell<B: ShellExecutor>(
    backend: &B,
    path: &str,
    command: &str,
    reopen: Option<bool>,
) -> CuResult<Value> {
    execute_coherently(backend, Some(path), command, reopen, None).await
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::process::Command;
    use std::sync::Mutex;
    use std::time::{SystemTime, UNIX_EPOCH};

    use axp_cu_core::{
        BoxFuture, CuError, CuResult, ExecResult, PostconditionSpec, ShellExecutor, SyncStrategy,
    };
    use base64::Engine as _;
    use serde_json::{Value, json};

    use super::{
        build_python_command, execute_coherently, inspect_resource, run_coherent_file_tx,
        run_coherent_shell,
    };

    struct MockShell {
        commands: Mutex<Vec<String>>,
        responses: Mutex<VecDeque<CuResult<ExecResult>>>,
    }

    impl MockShell {
        fn new(responses: Vec<CuResult<ExecResult>>) -> Self {
            Self {
                commands: Mutex::new(Vec::new()),
                responses: Mutex::new(VecDeque::from(responses)),
            }
        }

        fn recorded_commands(&self) -> Vec<String> {
            self.commands.lock().expect("lock commands").clone()
        }
    }

    impl ShellExecutor for MockShell {
        fn exec_shell(&self, command: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
            self.commands
                .lock()
                .expect("lock commands")
                .push(command.to_string());
            let next = self
                .responses
                .lock()
                .expect("lock responses")
                .pop_front()
                .unwrap_or_else(|| Err(CuError::Backend("unexpected exec_shell call".into())));
            Box::pin(async move { next })
        }
    }

    fn ok_json(val: Value) -> CuResult<ExecResult> {
        Ok(ExecResult {
            status: "success".to_string(),
            output: val.to_string(),
            error: String::new(),
            returncode: 0,
        })
    }

    #[tokio::test]
    async fn inspect_resource_rejects_empty_path() {
        let mock = MockShell::new(vec![]);
        let err = inspect_resource(&mock, "   ")
            .await
            .expect_err("empty path must fail");
        assert!(matches!(err, CuError::InvalidInput(_)));
        assert!(mock.recorded_commands().is_empty());
    }

    #[tokio::test]
    async fn inspect_resource_classifies_known_and_unknown_owners() {
        let mock = MockShell::new(vec![
            ok_json(json!({
                "path": "/tmp/book.xlsx",
                "exists": true,
                "size_bytes": 4096,
                "mtime_ns": 100,
                "owners": [{ "pid": 42, "app": "soffice.bin", "lock_file": "/tmp/.~lock.book.xlsx#" }],
                "lock_files": ["/tmp/.~lock.book.xlsx#"]
            })),
            ok_json(json!({
                "path": "/tmp/notes.txt",
                "exists": true,
                "size_bytes": 512,
                "mtime_ns": 200,
                "owners": [{ "pid": 99, "app": "custom_pad", "lock_file": null }],
                "lock_files": []
            })),
        ]);

        let lo_state = inspect_resource(&mock, "/tmp/book.xlsx")
            .await
            .expect("inspect libreoffice state");
        assert_eq!(lo_state.recommended_strategy, SyncStrategy::CloseEditReopen);
        assert!(!lo_state.fallback_to_visual);
        assert!(lo_state.dirty_likely);

        let unknown_state = inspect_resource(&mock, "/tmp/notes.txt")
            .await
            .expect("inspect unknown state");
        assert_eq!(
            unknown_state.recommended_strategy,
            SyncStrategy::VisualFallback
        );
        assert!(unknown_state.fallback_to_visual);
        assert!(unknown_state.dirty_likely);
    }

    #[tokio::test]
    async fn coherent_tx_short_circuits_on_unknown_owner_unless_forced() {
        let unknown_inspect = ok_json(json!({
            "path": "/tmp/notes.txt",
            "exists": true,
            "size_bytes": 128,
            "mtime_ns": 500,
            "owners": [{ "pid": 77, "app": "nano", "lock_file": null }],
            "lock_files": []
        }));

        let mock_guard = MockShell::new(vec![unknown_inspect]);
        let res = run_coherent_file_tx(
            &mock_guard,
            "/tmp/notes.txt",
            "result = {'edited': True}",
            &json!({}),
            None,
            false,
        )
        .await
        .expect("guard response");
        assert_eq!(res["ok"], false);
        assert_eq!(res["fallback_to_visual"], true);
        assert_eq!(res["state"]["recommended_strategy"], "visual_fallback");
        assert_eq!(mock_guard.recorded_commands().len(), 1);
    }

    #[tokio::test]
    async fn coherent_tx_executes_and_returns_verification() {
        let mock = MockShell::new(vec![
            ok_json(json!({
                "path": "/tmp/book.xlsx",
                "exists": true,
                "size_bytes": 2048,
                "mtime_ns": 1000,
                "owners": [{ "pid": 12, "app": "soffice.bin", "lock_file": "/tmp/.~lock.book.xlsx#" }],
                "lock_files": ["/tmp/.~lock.book.xlsx#"]
            })),
            ok_json(json!({
                "result": { "edits_applied": 2 },
                "verification": {
                    "verified": true,
                    "before_mtime_ns": 1000,
                    "after_mtime_ns": 2000,
                    "after_size_bytes": 2096,
                    "reopened": true,
                    "notes": "file readable; mtime updated; reopened via libreoffice"
                },
                "raw_state": {
                    "path": "/tmp/book.xlsx",
                    "exists": true,
                    "size_bytes": 2096,
                    "mtime_ns": 2000,
                    "owners": [{ "pid": 15, "app": "soffice.bin", "lock_file": "/tmp/.~lock.book.xlsx#" }],
                    "lock_files": ["/tmp/.~lock.book.xlsx#"]
                }
            })),
        ]);

        let out = run_coherent_file_tx(
            &mock,
            "/tmp/book.xlsx",
            "result = {'edits_applied': 2}",
            &json!({"k": "v"}),
            None,
            false,
        )
        .await
        .expect("tx succeeds");
        assert_eq!(out["ok"], true);
        assert_eq!(out["result"]["edits_applied"], 2);
        assert_eq!(out["verification"]["verified"], true);
        assert_eq!(out["verification"]["reopened"], true);
        assert_eq!(out["state"]["recommended_strategy"], "close_edit_reopen");
        assert_eq!(mock.recorded_commands().len(), 2);
    }

    #[test]
    fn python_command_encodes_payload_via_base64() {
        let payload = json!({ "path": "/tmp/a 'b' $(id).txt" });
        let cmd = build_python_command("print(1)", &payload).expect("build cmd");
        assert!(!cmd.contains("$(id)"));
        let b64 = cmd.split_whitespace().last().expect("b64 arg");
        let decoded: Value = serde_json::from_slice(
            &base64::engine::general_purpose::STANDARD
                .decode(b64)
                .expect("decode"),
        )
        .expect("json");
        assert_eq!(decoded["path"], "/tmp/a 'b' $(id).txt");
    }

    #[test]
    fn python_command_full_tx_script_stays_under_windows_cli_limit() {
        let tx_script = format!("{}\n{}", super::PY_INSPECT_HELPER, super::TX_SCRIPT_BODY);
        let payload = json!({
            "path": "/home/user/.config/google-chrome/Default/Preferences",
            "mode": "shell",
            "shell_command": "python3 -c 'import json; print(1)'",
            "close_pids": [1234, 5678],
            "reopen_cmdline": [
                "/usr/bin/google-chrome",
                "--remote-debugging-port=9222",
                "--no-first-run",
            ],
            "postcondition": {
                "readiness_command": "test -f /tmp/ready",
                "verify_command": "grep -q expected /home/user/.config/google-chrome/Default/Preferences",
                "timeout_ms": 5000,
                "poll_interval_ms": 100,
            },
            "max_output_bytes": super::MAX_POSTCONDITION_OUTPUT_BYTES,
        });
        let cmd = build_python_command(&tx_script, &payload).expect("build full tx cmd");
        assert!(
            cmd.len() < 8000,
            "compressed full tx command ({} bytes) must stay below Windows 8191-char CLI limit",
            cmd.len()
        );
        assert!(
            !cmd.contains("\\\""),
            "command must not embed escaped double quotes inside single quotes"
        );
    }

    #[tokio::test]
    async fn coherent_shell_preserves_chrome_cmdline_and_verifies() {
        let chrome_cmdline = vec![
            "/usr/bin/google-chrome".to_string(),
            "--remote-debugging-port=9222".to_string(),
            "--no-first-run".to_string(),
        ];
        let mock = MockShell::new(vec![
            ok_json(json!({
                "path": "/home/user/.config/google-chrome/Default/Preferences",
                "exists": true,
                "size_bytes": 1024,
                "mtime_ns": 1000,
                "owners": [{
                    "pid": 512,
                    "app": "chrome",
                    "lock_file": null,
                    "cmdline": chrome_cmdline,
                }],
                "lock_files": []
            })),
            ok_json(json!({
                "result": {
                    "returncode": 0,
                    "stdout": "updated\n",
                    "stderr": ""
                },
                "verification": {
                    "verified": true,
                    "before_mtime_ns": 1000,
                    "after_mtime_ns": 2000,
                    "after_size_bytes": 1048,
                    "reopened": true,
                    "notes": "file readable; mtime updated; reopened via /usr/bin/google-chrome"
                },
                "raw_state": {
                    "path": "/home/user/.config/google-chrome/Default/Preferences",
                    "exists": true,
                    "size_bytes": 1048,
                    "mtime_ns": 2000,
                    "owners": [{
                        "pid": 612,
                        "app": "chrome",
                        "lock_file": null,
                        "cmdline": chrome_cmdline,
                    }],
                    "lock_files": []
                }
            })),
        ]);

        let out = run_coherent_shell(
            &mock,
            "/home/user/.config/google-chrome/Default/Preferences",
            "jq '.foo=1' Preferences > tmp && mv tmp Preferences",
            None,
        )
        .await
        .expect("coherent shell succeeds");

        assert_eq!(out["ok"], true);
        assert_eq!(out["result"]["returncode"], 0);
        assert_eq!(out["verification"]["verified"], true);
        assert_eq!(out["verification"]["reopened"], true);
        assert_eq!(out["state"]["recommended_strategy"], "close_edit_reopen");
        assert_eq!(out["state"]["owners"][0]["cmdline"], json!(chrome_cmdline));

        let cmds = mock.recorded_commands();
        assert_eq!(cmds.len(), 2);
        let tx_b64 = cmds[1].split_whitespace().last().expect("tx payload b64");
        let tx_payload: Value = serde_json::from_slice(
            &base64::engine::general_purpose::STANDARD
                .decode(tx_b64)
                .expect("decode tx payload"),
        )
        .expect("tx json");
        assert_eq!(
            tx_payload["shell_command"],
            "jq '.foo=1' Preferences > tmp && mv tmp Preferences"
        );
        assert_eq!(tx_payload["owners"][0]["cmdline"], json!(chrome_cmdline));
    }

    #[tokio::test]
    async fn coherent_shell_rejects_empty_inputs_and_guards_unknown_owner() {
        let mock_empty = MockShell::new(vec![]);
        let err = run_coherent_shell(&mock_empty, "/tmp/x", "   ", None)
            .await
            .expect_err("empty command must fail");
        assert!(matches!(err, CuError::InvalidInput(_)));
        assert!(mock_empty.recorded_commands().is_empty());

        let mock_guard = MockShell::new(vec![ok_json(json!({
            "path": "/tmp/notes.txt",
            "exists": true,
            "size_bytes": 128,
            "mtime_ns": 500,
            "owners": [{ "pid": 77, "app": "nano", "lock_file": null, "cmdline": ["nano", "/tmp/notes.txt"] }],
            "lock_files": []
        }))]);
        let res = run_coherent_shell(
            &mock_guard,
            "/tmp/notes.txt",
            "echo hi > /tmp/notes.txt",
            None,
        )
        .await
        .expect("guard response");
        assert_eq!(res["ok"], false);
        assert_eq!(res["fallback_to_visual"], true);
        assert_eq!(mock_guard.recorded_commands().len(), 1);
    }

    fn find_python_executable() -> &'static str {
        for candidate in ["python3", "python"] {
            if Command::new(candidate)
                .arg("--version")
                .output()
                .is_ok_and(|o| o.status.success())
            {
                return candidate;
            }
        }
        "python3"
    }

    struct LocalPythonShell {
        python: &'static str,
    }

    impl LocalPythonShell {
        fn new() -> Self {
            Self {
                python: find_python_executable(),
            }
        }
    }

    impl ShellExecutor for LocalPythonShell {
        fn exec_shell(&self, command: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
            let python = self.python;
            let mut rev = command.split_whitespace().rev();
            let payload_b64 = rev.next().unwrap_or_default().to_string();
            let script_b64 = rev.next().unwrap_or_default().to_string();
            Box::pin(async move {
                let output = Command::new(python)
                    .args([
                        "-c",
                        "import base64,sys,zlib; exec(zlib.decompress(base64.b64decode(sys.argv[1])).decode())",
                        &script_b64,
                        &payload_b64,
                    ])
                    .output()
                    .map_err(|e| CuError::Backend(format!("spawn {python}: {e}")))?;
                Ok(ExecResult {
                    status: if output.status.success() {
                        "success".to_string()
                    } else {
                        "error".to_string()
                    },
                    output: String::from_utf8_lossy(&output.stdout).into_owned(),
                    error: String::from_utf8_lossy(&output.stderr).into_owned(),
                    returncode: output.status.code().unwrap_or(1),
                })
            })
        }
    }

    #[tokio::test]
    async fn execute_coherently_path_none_with_passing_verify_reaches_verified() {
        let shell = LocalPythonShell::new();
        let py = shell.python;
        let cmd = format!(r#"{py} -c "print('applied')""#);
        let spec = PostconditionSpec {
            verify_command: Some(format!(r#"{py} -c "print('verified ok')""#)),
            ..PostconditionSpec::default()
        };

        let out = execute_coherently(&shell, None, &cmd, None, Some(&spec))
            .await
            .expect("execute_coherently succeeds");

        assert_eq!(out["ok"], true);
        assert!(out["verification"].is_null());
        assert!(out["state"].is_null());
        assert_eq!(out["postcondition"]["reached_stage"], "verified");
        assert_eq!(out["postcondition"]["applied"], true);
        assert_eq!(out["postcondition"]["persisted"], true);
        assert_eq!(out["postcondition"]["effective"], true);
        assert_eq!(out["postcondition"]["verified"], true);
        assert_eq!(out["postcondition"]["verify_exit_code"], 0);
        assert!(
            out["postcondition"]["verify_stdout"]
                .as_str()
                .unwrap_or_default()
                .contains("verified ok")
        );
        assert_eq!(out["postcondition"]["attempts"], 1);
    }

    #[tokio::test]
    async fn execute_coherently_readiness_succeeds_on_retry() {
        let shell = LocalPythonShell::new();
        let py = shell.python;
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock")
            .as_nanos();
        let counter_path = std::env::temp_dir().join(format!(
            "axp_cu_p0b_retry_{}_{}.txt",
            std::process::id(),
            unique
        ));
        let _ = std::fs::remove_file(&counter_path);
        let counter_str = counter_path.to_string_lossy().replace('\\', "/");

        let cmd = format!(r#"{py} -c "print('mutated')""#);
        let readiness = format!(
            r#"{py} -c "import os,sys; p='{counter_str}'; n=int(open(p).read()) if os.path.exists(p) else 0; open(p,'w').write(str(n+1)); sys.exit(1 if n==0 else 0)""#
        );
        let spec = PostconditionSpec {
            readiness_command: Some(readiness),
            timeout_ms: 2_000,
            poll_interval_ms: 50,
            ..PostconditionSpec::default()
        };

        let out = execute_coherently(&shell, None, &cmd, None, Some(&spec))
            .await
            .expect("readiness retry succeeds");
        let _ = std::fs::remove_file(&counter_path);

        assert_eq!(out["ok"], true);
        assert_eq!(out["postcondition"]["effective"], true);
        assert_eq!(out["postcondition"]["reached_stage"], "effective");
        assert!(
            out["postcondition"]["attempts"].as_u64().unwrap_or(0) >= 2,
            "expected at least 2 readiness attempts, got {}",
            out["postcondition"]["attempts"]
        );
    }

    #[tokio::test]
    async fn execute_coherently_failing_verify_returns_ok_false_at_effective() {
        let shell = LocalPythonShell::new();
        let py = shell.python;
        let cmd = format!(r#"{py} -c "print('mutated')""#);
        let spec = PostconditionSpec {
            verify_command: Some(format!(
                r#"{py} -c "import sys; sys.stderr.write('mismatch'); sys.exit(7)""#
            )),
            timeout_ms: 250,
            poll_interval_ms: 50,
            ..PostconditionSpec::default()
        };

        let out = execute_coherently(&shell, None, &cmd, None, Some(&spec))
            .await
            .expect("failing verify returns structured report");

        assert_eq!(out["ok"], false);
        assert_eq!(out["postcondition"]["reached_stage"], "effective");
        assert_eq!(out["postcondition"]["applied"], true);
        assert_eq!(out["postcondition"]["persisted"], true);
        assert_eq!(out["postcondition"]["effective"], true);
        assert_eq!(out["postcondition"]["verified"], false);
        assert_eq!(out["postcondition"]["verify_exit_code"], 7);
        assert_eq!(out["postcondition"]["verify_stderr"], "mismatch");
    }

    #[tokio::test]
    async fn execute_coherently_rejects_reopen_without_path() {
        let mock = MockShell::new(vec![]);
        let err = execute_coherently(&mock, None, "echo hi", Some(true), None)
            .await
            .expect_err("reopen without path must fail");
        assert!(matches!(err, CuError::InvalidInput(_)));
        assert!(mock.recorded_commands().is_empty());
    }
}
