import os
import shutil
import sqlite3
import subprocess
import threading
import time
import json
import sys
from collections import OrderedDict

import gi
gi.require_version("Nautilus", "4.0")
from gi.repository import Gio, GLib, GObject, Nautilus

STATUS_CACHE = OrderedDict()
STATUS_CACHE_TTL = 2.0
MAX_STATUS_CACHE = 2000
TRANSIENT_STATES = {}
TRANSIENT_TTL = 60.0
TRACKED_FILES = OrderedDict()
TRACKED_TTL = 600.0
MAX_TRACKED_FILES = 500
PENDING_STATES = OrderedDict()
REFRESH_INTERVAL_MS = 1500
REFRESH_TIMER_STARTED = False
POLL_IN_PROGRESS = False
POLL_QUEUED = False
PATH_CACHE = {}
PATH_CACHE_TTL = 10.0
PENDING_PATHS = OrderedDict()
PATH_READ_IN_PROGRESS = False
PATH_READ_QUEUED = False
STATE_LOCK = threading.Lock()
LOG_PATH = os.path.expanduser("~/.local/state/twodrive/nautilus.log")


def twodrive_bin():
    return shutil.which("twodrive") or os.path.expanduser("~/.local/bin/twodrive")


def mount_dir():
    return os.path.expanduser("~/TwoDrive/OneDrive")


def cloud_path_from_local_path(path):
    root = os.path.abspath(mount_dir())
    resolved = os.path.abspath(path)
    # Called by the helper process only: even readlink outside our mount can
    # block on another filesystem. Stop as soon as a shortcut enters our mount.
    for _ in range(40):
        if resolved == root or resolved.startswith(root + os.sep):
            break
        parts = resolved.strip(os.sep).split(os.sep)
        prefix = os.sep
        for index, part in enumerate(parts):
            prefix = os.path.join(prefix, part)
            try:
                target = os.readlink(prefix)
            except OSError:
                continue
            resolved = os.path.abspath(os.path.join(
                os.path.dirname(prefix), target, *parts[index + 1:]
            ))
            break
        else:
            break
    try:
        if os.path.commonpath((resolved, root)) != root:
            return None
    except ValueError:
        return None
    if resolved == root:
        return "/"
    return "/" + os.path.relpath(resolved, root)


def cloud_path(file_info):
    location = file_info.get_location()
    path = location.get_path() if location else None
    if not path:
        return None
    path = os.path.abspath(path)
    root = os.path.abspath(mount_dir())
    if path == root:
        return "/"
    if path.startswith(root + os.sep):
        return "/" + os.path.relpath(path, root)
    cached = PATH_CACHE.get(path)
    if cached and time.monotonic() - cached[0] < PATH_CACHE_TTL:
        return cached[1]
    PENDING_PATHS[path] = file_info
    queue_path_read()
    return None


def queue_path_read():
    global PATH_READ_QUEUED
    if PATH_READ_QUEUED or PATH_READ_IN_PROGRESS:
        return
    PATH_READ_QUEUED = True
    GLib.idle_add(resolve_pending_paths)


def resolve_pending_paths():
    global PATH_READ_QUEUED, PATH_READ_IN_PROGRESS
    PATH_READ_QUEUED = False
    # Bound each helper request, not the number of first visits awaiting it.
    pending = {}
    while PENDING_PATHS and len(pending) < MAX_TRACKED_FILES:
        path, file_info = PENDING_PATHS.popitem(last=False)
        pending[path] = file_info
    if not pending:
        return False
    PATH_READ_IN_PROGRESS = True

    def finished(resolved):
        global PATH_READ_IN_PROGRESS
        # Cache failures briefly too; an unavailable mount must not cause a
        # subprocess retry loop. A later Nautilus refresh can retry it.
        now = time.monotonic()
        for path in pending:
            PATH_CACHE.pop(path, None)
            PATH_CACHE[path] = (now, resolved.get(path))
        while len(PATH_CACHE) > MAX_TRACKED_FILES * 4:
            PATH_CACHE.pop(next(iter(PATH_CACHE)))
        try:
            for path, file_info in pending.items():
                if resolved.get(path):
                    refresh_file(file_info)
        finally:
            PATH_READ_IN_PROGRESS = False
            if PENDING_PATHS:
                queue_path_read()

    read_helper_async(list(pending), finished, "--resolve-paths")
    return False


def aggregate_directory_flags(directory_state, has_error, has_syncing, has_local, has_pending_release=False, has_pending_pin=False):
    if directory_state in {"conflict", "error", "incomplete"} or has_error:
        return "error"
    if has_syncing:
        return "uploading_release_pending" if has_pending_release else "uploading"
    if has_pending_pin:
        return "pin_pending"
    if directory_state == "pinned":
        return "pinned"
    if has_local:
        return "cached"
    return "online_only"


def directory_state_for(conn, path, state):
    prefix = path.rstrip("/") + "/"
    has_error, has_syncing, has_local, has_pending_release, has_pending_pin = conn.execute(
        """
        SELECT
            EXISTS(
                SELECT 1 FROM files
                WHERE is_dir = 0 AND path >= ? AND path < ?
                  AND state IN ('conflict', 'error', 'incomplete')
            ),
            EXISTS(
                SELECT 1 FROM files
                WHERE is_dir = 0 AND path >= ? AND path < ?
                  AND (state IN ('writing', 'dirty', 'uploading')
                       OR (state = 'hydrating' AND pin_explicit = 0 AND pin_origin_remote_id IS NULL))
            ),
            EXISTS(
                SELECT 1 FROM files
                WHERE is_dir = 0 AND path >= ? AND path < ?
                  AND (
                      state IN ('cached', 'synced', 'pinned')
                      OR coalesce(cache_path, '') != ''
                  )
            ),
            EXISTS(
                SELECT 1 FROM files
                WHERE is_dir = 0 AND path >= ? AND path < ?
                  AND release_pending = 1 AND state IN ('writing', 'dirty', 'uploading')
            ),
            EXISTS(
                SELECT 1 FROM files
                WHERE is_dir = 0 AND path >= ? AND path < ?
                  AND (pin_explicit = 1 OR pin_origin_remote_id IS NOT NULL OR state = 'pinned')
                  AND coalesce(cache_path, '') = ''
                  AND state IN ('online_only', 'hydrating', 'pinned')
            )
        """,
        (prefix, path.rstrip("/") + "0") * 5,
    ).fetchone()
    return aggregate_directory_flags(state, has_error, has_syncing, has_local, has_pending_release, has_pending_pin)


def file_display_state(state, release_pending, effective_pinned=False, cache_path=None):
    if release_pending and state in {"writing", "dirty", "uploading"}:
        return "uploading_release_pending"
    # begin_hydration can already set state=pinned before it publishes cache.
    # Policy alone is not proof that the content is available offline.
    if (effective_pinned or state == "pinned") and not cache_path and state in {"online_only", "hydrating", "pinned"}:
        return "pin_pending"
    return state


def emblems_for_state(state):
    if state == "pin_pending":
        return ["emblem-twodrive-cloud", "emblem-twodrive-pinned"]
    if state == "uploading_release_pending":
        return ["emblem-twodrive-cloud", "emblem-twodrive-syncing"]
    emblem = {
        "online_only": "emblem-twodrive-cloud",
        "hydrating": "emblem-twodrive-syncing",
        "writing": "emblem-twodrive-syncing",
        "dirty": "emblem-twodrive-syncing",
        "uploading": "emblem-twodrive-syncing",
        "cached": "emblem-twodrive-synced",
        "synced": "emblem-twodrive-synced",
        "pinned": "emblem-twodrive-pinned",
        "incomplete": "emblem-twodrive-error",
        "conflict": "emblem-twodrive-error",
        "error": "emblem-twodrive-error",
    }.get(state)
    return [emblem] if emblem else []


def run_local_async(args, callback):
    command = [twodrive_bin(), *args]
    try:
        process = Gio.Subprocess.new(
            command,
            Gio.SubprocessFlags.STDOUT_PIPE | Gio.SubprocessFlags.STDERR_MERGE,
        )
    except Exception as exc:
        GLib.idle_add(callback, subprocess.CompletedProcess(command, 1, f"{type(exc).__name__}: {exc}"))
        return

    timed_out = False

    def timeout():
        nonlocal timer, timed_out
        timer = 0
        timed_out = True
        process.force_exit()
        return False

    timer = GLib.timeout_add_seconds(3600, timeout)

    def finished(source, result):
        nonlocal timer
        if timer:
            GLib.source_remove(timer)
            timer = 0
        try:
            _ok, output, _error = source.communicate_utf8_finish(result)
            if timed_out:
                output += "\nCommand timed out after 3600 seconds"
            rc = source.get_exit_status() if source.get_if_exited() and not timed_out else 1
            completed = subprocess.CompletedProcess(command, rc, output)
        except Exception as exc:
            completed = subprocess.CompletedProcess(command, 1, f"{type(exc).__name__}: {exc}")
        callback(completed)

    process.communicate_utf8_async(None, None, finished)


def selected_paths(files):
    selected = []
    seen = set()
    for file_info in files:
        path = cloud_path(file_info)
        if path and path not in seen:
            selected.append((path, file_info))
            seen.add(path)
    return selected


def set_transient(paths, state):
    now = time.monotonic()
    with STATE_LOCK:
        for path in paths:
            TRANSIENT_STATES[path] = (now, state)
            STATUS_CACHE.pop(path, None)


def clear_transient(paths):
    with STATE_LOCK:
        for path in paths:
            TRANSIENT_STATES.pop(path, None)
            STATUS_CACHE.pop(path, None)


def start_refresh_timer():
    global REFRESH_TIMER_STARTED
    with STATE_LOCK:
        if REFRESH_TIMER_STARTED:
            return
        REFRESH_TIMER_STARTED = True
    GLib.timeout_add(REFRESH_INTERVAL_MS, poll_tracked_files)


def register_file_info(path, file_info, state, needs_read):
    now = time.monotonic()
    with STATE_LOCK:
        entry = {"file_info": file_info, "state": state, "seen": now}
        TRACKED_FILES[path] = entry
        TRACKED_FILES.move_to_end(path)
        if len(TRACKED_FILES) > MAX_TRACKED_FILES:
            TRACKED_FILES.popitem(last=False)
        # A file still needs its first answer even if it leaves the polling
        # window before the next idle callback or while the helper is running.
        if needs_read:
            PENDING_STATES[path] = entry
    start_refresh_timer()
    if needs_read:
        queue_state_poll()


def cache_status_locked(path, now, data):
    STATUS_CACHE[path] = (now, data)
    STATUS_CACHE.move_to_end(path)
    if len(STATUS_CACHE) > MAX_STATUS_CACHE:
        STATUS_CACHE.popitem(last=False)


def status_for(path):
    now = time.monotonic()
    with STATE_LOCK:
        transient = TRANSIENT_STATES.get(path)
        if transient and now - transient[0] < TRANSIENT_TTL:
            return {"state": transient[1]}
        if transient:
            TRANSIENT_STATES.pop(path, None)

        cached = STATUS_CACHE.get(path)
        if cached and now - cached[0] < STATUS_CACHE_TTL:
            return cached[1]

    db_path = os.path.expanduser("~/.local/share/twodrive/twodrive.sqlite3")
    data = {"state": "unknown"}
    try:
        conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True, timeout=0.2)
        row = conn.execute(
            "select state, coalesce(cache_path, ''), is_dir, size, release_pending, pin_explicit, pin_origin_remote_id from files where path = ?",
            (path,),
        ).fetchone()
        if row:
            data = {
                "state": file_display_state(row[0], row[4], bool(row[5]) or row[6] is not None, row[1]),
                "cache_path": row[1],
                "is_dir": str(bool(row[2])).lower(),
                "size": str(row[3]),
            }
            if row[2]:
                data["state"] = directory_state_for(conn, path, row[0])
        conn.close()
    except Exception:
        pass
    with STATE_LOCK:
        cache_status_locked(path, now, data)
    return data


def db_states_for(paths):
    if not paths:
        return {}

    db_path = os.path.expanduser("~/.local/share/twodrive/twodrive.sqlite3")
    states = {}
    try:
        conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True, timeout=0.05)
        for index in range(0, len(paths), 200):
            chunk = paths[index : index + 200]
            placeholders = ",".join("?" for _path in chunk)
            rows = conn.execute(
                f"select path, state, is_dir, release_pending, pin_explicit, pin_origin_remote_id, cache_path from files where path in ({placeholders})",
                chunk,
            ).fetchall()
            for path, state, is_dir, release_pending, pin_explicit, pin_origin, cache_path in rows:
                states[path] = (directory_state_for(conn, path, state) if is_dir
                                else file_display_state(state, release_pending, bool(pin_explicit) or pin_origin is not None, cache_path))
        conn.close()
    except Exception as exc:
        log(f"state poll failed: {exc}")
    return states


def read_states_async(paths, callback):
    read_helper_async(paths, callback, "--read-states")


def read_helper_async(paths, callback, operation):
    # nautilus-python 4.0 can retain the GIL while its native main loop is idle.
    # Use a child process and Gio callbacks, not Python worker threads, so the
    # first lookup completes even when the user does not click or refresh.
    try:
        process = Gio.Subprocess.new(
            ["/usr/bin/python3", os.path.abspath(__file__), operation],
            Gio.SubprocessFlags.STDIN_PIPE | Gio.SubprocessFlags.STDOUT_PIPE
            | Gio.SubprocessFlags.STDERR_PIPE,
        )
    except Exception as exc:
        log(f"state reader start failed: {exc}")
        GLib.idle_add(callback, {})
        return

    def timeout():
        nonlocal timer
        timer = 0
        process.force_exit()
        return False

    timer = GLib.timeout_add_seconds(5, timeout)

    def finished(source, result):
        nonlocal timer
        if timer:
            GLib.source_remove(timer)
            timer = 0
        states = {}
        try:
            _ok, output, error = source.communicate_utf8_finish(result)
            if not source.get_successful():
                raise RuntimeError(error.strip() or "state reader exited unsuccessfully")
            states = json.loads(output)
        except Exception as exc:
            log(f"state reader failed: {exc}")
        callback(states)

    process.communicate_utf8_async(json.dumps(paths), None, finished)


def queue_state_poll():
    global POLL_QUEUED
    with STATE_LOCK:
        if POLL_QUEUED or POLL_IN_PROGRESS:
            return
        POLL_QUEUED = True

    def run():
        global POLL_QUEUED
        with STATE_LOCK:
            POLL_QUEUED = False
        poll_tracked_files()
        return False

    # Coalesce all file callbacks in this main-loop turn into one read.
    GLib.idle_add(run)


def poll_tracked_files():
    global POLL_IN_PROGRESS
    with STATE_LOCK:
        if POLL_IN_PROGRESS:
            return True
        now = time.monotonic()
        for path, entry in list(TRACKED_FILES.items()):
            if now - entry["seen"] > TRACKED_TTL:
                TRACKED_FILES.pop(path)
        # Cache entries can outlive their tracked file. Expire them even when
        # no files remain to poll, keeping recent badges across helper failures.
        for path, (updated, _) in list(STATUS_CACHE.items()):
            if path not in TRACKED_FILES and now - updated >= STATUS_CACHE_TTL:
                STATUS_CACHE.pop(path)
        for path, (updated, _) in list(TRANSIENT_STATES.items()):
            if now - updated >= TRANSIENT_TTL:
                TRANSIENT_STATES.pop(path)

        batch = {}
        while PENDING_STATES and len(batch) < MAX_TRACKED_FILES:
            path, entry = PENDING_STATES.popitem(last=False)
            if now - entry["seen"] <= TRACKED_TTL:
                batch[path] = entry
        if not batch:
            batch = dict(TRACKED_FILES)
        if not batch:
            return True
        POLL_IN_PROGRESS = True

    def finished(states):
        global POLL_IN_PROGRESS
        try:
            refresh_tracked_states(states, batch)
        finally:
            with STATE_LOCK:
                POLL_IN_PROGRESS = False
                pending = bool(PENDING_STATES)
            if pending:
                queue_state_poll()

    read_states_async(list(batch), finished)
    return True


def refresh_tracked_states(db_states, batch=None):
    refresh_targets = []
    now = time.monotonic()
    with STATE_LOCK:
        # Only process the requested paths. Newly registered files must not
        # acquire a fresh "unknown" cache entry from an older batch.
        if batch is None:
            batch = TRACKED_FILES
        for path, entry in batch.items():
            # A repeated provider call can replace the FileInfo during a read.
            entry = PENDING_STATES.get(path) or TRACKED_FILES.get(path, entry)
            if now - entry["seen"] > TRACKED_TTL:
                continue

            transient = TRANSIENT_STATES.get(path)
            # Once persisted work changes state, it takes over from the immediate
            # menu feedback, even if a multi-item command is still running.
            if transient and transient[1] == "pin_pending" and db_states.get(path) not in {None, "online_only", "unknown"}:
                TRANSIENT_STATES.pop(path, None)
                transient = None
            if transient and now - transient[0] < TRANSIENT_TTL:
                state = transient[1]
            else:
                if transient:
                    TRANSIENT_STATES.pop(path, None)
                # A temporary database/read failure must not erase a known badge.
                state = db_states.get(path, entry.get("state", "unknown"))

            if state != entry.get("state"):
                entry["state"] = state
                refresh_targets.append(entry["file_info"])
                log(f"state changed path={path} state={state}")
            cache_status_locked(path, now, {"state": state})

    for file_info in refresh_targets:
        refresh_file(file_info)
    return True


def notify(title, body):
    try:
        subprocess.Popen(["notify-send", title, body[:4000]])
    except Exception:
        pass


def log(message):
    try:
        os.makedirs(os.path.dirname(LOG_PATH), exist_ok=True)
        with open(LOG_PATH, "a", encoding="utf-8") as handle:
            handle.write(f"{time.strftime('%Y-%m-%d %H:%M:%S')} {message}\n")
    except Exception:
        pass


def refresh_file(file_info):
    try:
        file_info.invalidate_extension_info()
    except Exception as exc:
        log(f"refresh failed: {exc}")
    return False


def refresh_files(file_infos):
    for file_info in file_infos:
        refresh_file(file_info)
    return False


def schedule_refreshes(file_infos):
    GLib.idle_add(refresh_files, file_infos)
    for delay_ms in (800, 2000, 5000):
        GLib.timeout_add(delay_ms, refresh_files, file_infos)


def action_title(action):
    return {
        "release": "Release space",
        "pin": "Always keep on this device",
        "unpin": "Cancel always keep on this device",
        "sync": "Sync now",
        "status": "View status",
    }.get(action, action)


def run_action(action, paths, file_infos):
    log(f"action={action} paths={paths}")
    if action == "pin":
        with STATE_LOCK:
            pending = [path for path in paths if STATUS_CACHE.get(path, (0, {}))[1].get("state", "unknown")
                       in {"unknown", "online_only", "hydrating", "pin_pending"}]
        set_transient(pending, "pin_pending")
        # Apply the accepted request before starting any CLI/network work.
        refresh_files(file_infos)
    elif action in {"release", "unpin"}:
        clear_transient(paths)

    schedule_refreshes(file_infos)

    if action == "sync":
        def sync_finished(result):
            output = (result.stdout or "").strip()
            log(f"sync rc={result.returncode} output={output[:500]}")
            clear_transient(paths)
            if result.returncode:
                notify("TwoDrive sync failed", output or f"Command exited with status {result.returncode}")
            else:
                notify("TwoDrive sync", output or "sync finished")
            schedule_refreshes(file_infos)

        run_local_async(["sync"], sync_finished)
        return

    outputs = []
    failures = 0
    released_zero = 0

    def finished():
        if action == "status":
            notify("TwoDrive status", "\n\n".join(outputs[:20]))
            schedule_refreshes(file_infos)
            return

        title = f"TwoDrive {action_title(action)}"
        summary = f"{action_title(action)} finished for {len(paths)} item(s)"
        if failures:
            summary = f"{summary}; {failures} failed"
        if action == "release" and released_zero == len(paths):
            summary += "\nNo local cache was removed. Items may already be online-only."
        body = summary
        if outputs:
            body += "\n\n" + "\n".join(outputs[:12])
            if len(outputs) > 12:
                body += f"\n... {len(outputs) - 12} more item(s)"
        notify(title, body)
        schedule_refreshes(file_infos)

    def run_next(index):
        if index == len(paths):
            finished()
            return
        path = paths[index]

        def command_finished(result):
            nonlocal failures, released_zero
            output = result.stdout.strip() or (f"{path}: no status output" if action == "status"
                                               else f"{action} finished for {path}")
            log(f"{action} rc={result.returncode} path={path} output={output[:500]}")
            if action != "status":
                if result.returncode != 0:
                    failures += 1
                    output = f"{path}: command failed\n{output}"
                elif action == "release" and "released 0" in output and "queued 0" in output:
                    released_zero += 1
                clear_transient([path])
                schedule_refreshes(file_infos[index:index + 1])
            outputs.append(output)
            run_next(index + 1)

        run_local_async(["status-path" if action == "status" else action, path], command_finished)

    run_next(0)


def share_request(path, target, command, callback):
    # Never reuse run_local_async: its combined output may be logged. Even
    # passwords and email addresses go through stdin, never command arguments.
    flags = Gio.SubprocessFlags
    message = {"mount": mount_dir(), "request": {
        "path": path, "target": target, "command": command,
    }}
    try:
        process = Gio.Subprocess.new(
            [twodrive_bin(), "share"],
            flags.STDIN_PIPE | flags.STDOUT_PIPE | flags.STDERR_SILENCE,
        )
    except Exception:
        callback({"error": "share_failed"})
        return

    def timeout():
        nonlocal timer
        timer = 0
        process.force_exit()
        return False

    timer = GLib.timeout_add_seconds(120, timeout)

    def finished(source, result):
        if timer:
            GLib.source_remove(timer)
        try:
            _, output, _ = source.communicate_utf8_finish(result)
            reply = json.loads(output)
            if not timer or not source.get_successful() or not isinstance(reply, dict):
                raise ValueError
        except Exception:
            reply = {"error": "share_failed"}
        callback(reply)

    process.communicate_utf8_async(json.dumps(message), None, finished)


def share_text(en, zh):
    return zh if GLib.get_language_names()[0].startswith("zh") else en


def share_error(code):
    tr = share_text
    messages = {
        "link_mismatch": tr("OneDrive returned different or unverified link settings. Nothing copied. Refresh and review access.",
                            "OneDrive 返回的链接设置不同或无法核实。未复制，请刷新并核对已有权限。"),
        "not_synced": tr("Wait for this item to sync before sharing.", "请等此项目同步完成后再分享。"),
        "not_mounted": tr("Mount your OneDrive first.", "请先挂载 OneDrive。"),
        "selection_changed": tr("The item or its permissions changed. Reopen TwoDrive Share.",
                                "项目或权限已变更，请重新打开 TwoDrive Share。"),
        "item_not_found": tr("Item not found. Sync and reopen TwoDrive Share.", "未找到项目，请同步后重新打开分享。"),
        "permission_denied": tr("OneDrive denied access. Check your permissions or organization policy.",
                                "OneDrive 拒绝了请求，请检查你的权限或组织策略。"),
        "unsupported_share": tr("This account or link does not support those settings.", "此账户或链接不支持所选设置。"),
        "reauthentication_required": tr("Sign in to TwoDrive again.", "请重新登录 TwoDrive。"),
        "rate_limited_retry_later": tr("OneDrive is busy. Try again later.", "OneDrive 繁忙，请稍后重试。"),
        "invalid_email": tr("Enter one email address.", "请输入一个邮箱地址。"),
        "invalid_expiration": tr("Choose a future date.", "请选择未来的日期。"),
        "too_many_permissions": tr("Manage this large permission list in OneDrive.", "权限条目过多，请在 OneDrive 中管理。"),
    }
    return messages.get(code, tr("Could not verify the result. Refresh permissions before retrying.",
                                 "无法确认结果，请刷新权限后再试。"))


class ShareWindow:
    """One independent, non-blocking GTK 4 window per selection."""

    def __init__(self, path):
        gi.require_version("Gtk", "4.0")
        from gi.repository import Gtk
        self.Gtk = Gtk
        self.path, self.target = path, None
        self.busy = self.closed = False
        tr = share_text
        self.names = {
            "anonymous": tr("Anyone with the link", "任何持有链接的人"),
            "organization": tr("People in your organization", "组织内持有链接的人"),
            "users": tr("Specific people", "指定人员"),
            "direct": tr("Direct access", "直接授权"),
            "existingAccess": tr("People with access", "已有访问权限的人"),
        }
        self.roles = {"read": tr("Can view", "仅查看"), "write": tr("Can edit", "可编辑"),
                      "owner": tr("Owner", "所有者")}
        self.window = Gtk.Window(title="TwoDrive Share", default_width=460)
        self.window.connect("close-request", self.close)
        root = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=12,
                       margin_top=18, margin_bottom=18, margin_start=20, margin_end=20)
        self.window.set_child(root)
        title = self.label(os.path.basename(path))
        title.add_css_class("title-3")
        root.append(title)
        root.append(self.label("OneDrive  ·  " + path))
        self.form = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=9, sensitive=False)
        root.append(self.form)
        self.scope = Gtk.ComboBoxText()
        self.role = Gtk.ComboBoxText()
        for key in ("read", "write"):
            self.role.append(key, self.roles[key])
        self.role.set_active(0)
        for name, field in [(tr("Who can access", "谁能访问"), self.scope),
                            (tr("Permission", "链接权限"), self.role)]:
            row = Gtk.Box(spacing=10)
            row.append(self.label(name))
            row.append(field)
            self.form.append(row)
        self.email = Gtk.Entry(placeholder_text=tr("One email address", "一个邮箱地址"))
        self.password = Gtk.PasswordEntry(placeholder_text=tr("Link password (optional)", "链接密码（可选）"),
                                          show_peek_icon=True)
        self.expires = Gtk.Entry(placeholder_text=tr("Expiry (optional) · YYYY-MM-DD", "到期日（可选）· YYYY-MM-DD"))
        self.hint = self.label("")
        self.hint.add_css_class("dim-label")
        self.create = self.button("", self.submit)
        self.create.add_css_class("suggested-action")
        for widget in [self.email, self.password, self.expires, self.hint, self.create]:
            self.form.append(widget)
        self.scope.connect("changed", self.selection)
        self.form.set_visible(False)
        self.status = self.label("")
        root.append(self.status)
        header = Gtk.Box(spacing=10)
        heading = self.label(tr("Manage access", "管理已有分享"))
        heading.add_css_class("heading")
        header.append(heading)
        self.refresh = self.button(tr("Refresh", "刷新"), self.load)
        header.append(self.refresh)
        root.append(header)
        self.rows = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=8)
        scroll = Gtk.ScrolledWindow(min_content_height=100, max_content_height=230,
                                    propagate_natural_height=True, vexpand=True)
        scroll.set_policy(Gtk.PolicyType.NEVER, Gtk.PolicyType.AUTOMATIC)
        scroll.set_child(self.rows)
        root.append(scroll)
        self.window.present()
        self.load()

    def label(self, text):
        from gi.repository import Pango
        return self.Gtk.Label(label=text, xalign=0, hexpand=True, wrap=True,
                              wrap_mode=Pango.WrapMode.WORD_CHAR, max_width_chars=48)

    def button(self, text, action):
        button = self.Gtk.Button(label=text)
        button.connect("clicked", lambda _button: action())
        return button

    def close(self, *_args):
        self.closed = True
        self.password.set_text("")
        return False

    def selection(self, *_args):
        tr = share_text
        scope = self.scope.get_active_id()
        direct = scope == "direct"
        self.email.set_visible(direct)
        self.expires.set_visible(not direct)
        self.password.set_visible(not direct and self.personal)
        self.create.set_label(tr("Grant access and copy address", "授权并复制文件地址") if direct else
                              tr("Create or reuse link and copy", "创建或复用链接并复制"))
        self.hint.set_text({
            "direct": tr("Sign-in required. No email will be sent. Other access stays in place.",
                         "对方需要登录。不会发送邮件，也不会取消其他人的权限。"),
            "organization": tr("Requires an organization sign-in.", "接收者需要登录本组织账户。"),
            "anonymous": tr("Anyone with this link can access the item without signing in.",
                            "任何拿到链接的人都无须登录即可访问。"),
        }[scope])

    def confirm(self, title, detail, command):
        Gtk = self.Gtk
        dialog = Gtk.MessageDialog(transient_for=self.window, modal=True,
                                   destroy_with_parent=True, text=title, secondary_text=detail)
        dialog.add_button(share_text("Cancel", "取消"), Gtk.ResponseType.CANCEL)
        dialog.add_button(share_text("Confirm", "确认"), Gtk.ResponseType.OK)
        dialog.set_default_response(Gtk.ResponseType.CANCEL)

        def respond(prompt, response):
            prompt.destroy()
            if response == Gtk.ResponseType.OK and not self.closed:
                self.send(command)

        dialog.connect("response", respond)
        dialog.present()

    def submit(self):
        from datetime import date, datetime, time as day_time, timezone
        tr = share_text
        scope, role = self.scope.get_active_id(), self.role.get_active_id()
        if scope == "direct":
            address = self.email.get_text().strip()
            if not address or "@" not in address:
                self.status.set_text(share_error("invalid_email"))
                return
            command = {"action": "grant", "role": role, "email": address}
            who = address
        else:
            command = {"action": "create", "scope": scope, "role": role}
            who = self.names[scope]
            if self.personal and self.password.get_text():
                command["password"] = self.password.get_text()
            expiry = self.expires.get_text().strip()
            if expiry:
                try:
                    end = datetime.combine(date.fromisoformat(expiry), day_time(23, 59, 59))
                    command["expires"] = end.astimezone(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
                except (ValueError, OverflowError, OSError):
                    self.status.set_text(share_error("invalid_expiration"))
                    return
        details = [self.path, f"{who} · {self.roles[role]}", self.hint.get_text()]
        if "expires" in command:
            details.append(tr("Expires at end of day (local time) ", "本地时间当天结束时到期 ") + expiry)
        if "password" in command:
            details.append(tr("Password required", "需要密码"))
        self.confirm(tr("Share this item?", "确认分享此项目？"), "\n".join(details), command)

    def add_permission(self, p):
        tr = share_text
        row = self.Gtk.Box(orientation=self.Gtk.Orientation.VERTICAL, spacing=5)
        name = self.names.get(p["scope"], tr("Other access", "其他权限"))
        if p["scope"] == "direct" and p["recipient"]:
            name = p["recipient"]
        elif p.get("people"):
            name += " · " + p["people"]
        details = [name, self.roles.get(p["role"], tr("Other role", "其他角色"))]
        if p["inherited"]:
            details.append(tr("Inherited", "继承权限"))
        elif p["inherited"] is None:
            details.append(tr("Source unknown · Manage in OneDrive", "权限来源未知，请在 OneDrive 中管理"))
        if p["password"]:
            details.append(tr("Password protected", "有密码"))
        if p["expires"]:
            details.append((tr("Expired ", "已过期 ") if p["expired"] else
                            tr("Expires ", "到期 ")) + p["expires"])
        summary = " · ".join(details)
        row.append(self.label(summary))
        controls = self.Gtk.Box(spacing=6)
        key = p["key"]
        if p["copy"]:
            controls.append(self.button(tr("Copy link", "复制链接"),
                                        lambda: self.send({"action": "copy", "key": key})))
        if p["inherited"] is False and p["change"]:
            new = "read" if p["role"] == "write" else "write"
            action = tr("Set to ", "改为") + self.roles[new]
            controls.append(self.button(action, lambda: self.confirm(
                action + "?", self.path + "\n" + summary, {"action": "change", "key": key, "role": new})))
        if p["inherited"] is False and p["revoke"]:
            revoke = self.button(tr("Revoke", "撤销"), lambda: self.confirm(
                tr("Revoke this permission?", "撤销这项权限？"),
                self.path + "\n" + summary + "\n" + tr("Other permissions are unaffected.", "不影响其他权限。"),
                {"action": "revoke", "key": key}))
            revoke.add_css_class("destructive-action")
            controls.append(revoke)
        if controls.get_first_child():
            row.append(controls)
        self.rows.append(self.Gtk.Separator())
        self.rows.append(row)

    def show_list(self, reply):
        if self.target is None:
            self.target = reply["target"]
            self.personal = reply["personal"]
            scopes = ["anonymous", "direct"] if self.personal else ["organization", "direct", "anonymous"]
            for key in scopes:
                self.scope.append(key, self.names[key])
            self.scope.set_active(0)
            self.form.set_visible(True)
        while self.rows.get_first_child():
            self.rows.remove(self.rows.get_first_child())
        for permission in reply["permissions"]:
            self.add_permission(permission)
        if not reply["permissions"]:
            self.rows.append(self.label(share_text("No visible permissions.", "没有可见的分享权限。")))

    def load(self, notice=""):
        self.send({"action": "list"}, notice)

    def send(self, command, notice=""):
        if self.busy or self.closed:
            return
        self.busy = True
        action = command["action"]
        tr = share_text
        self.status.set_text(notice or tr("Contacting OneDrive…", "正在连接 OneDrive…"))
        for widget in (self.form, self.refresh, self.rows):
            widget.set_sensitive(False)

        def complete(reply):
            if self.closed:
                return
            self.busy = False
            for widget in (self.form, self.refresh, self.rows):
                widget.set_sensitive(True)
            if "error" in reply:
                self.status.set_text((notice + " " if notice else "") + share_error(reply["error"]))
                if action == "list" or reply["error"] in ("check_permissions", "link_mismatch", "selection_changed", "share_failed"):
                    self.form.set_sensitive(False)
                    self.rows.set_sensitive(False)
                return
            if action == "list":
                self.show_list(reply)
                self.status.set_text(notice)
                return
            if action in ("create", "copy", "grant"):
                try:
                    self.window.get_clipboard().set(reply["url"])
                    message = tr("Link copied.", "链接已复制。")
                    if reply.get("granted"):
                        message = tr("Access granted. Item address copied.", "已授权并复制项目地址。")
                    elif reply.get("reused"):
                        message = tr("Existing link copied.", "已有链接已复制。")
                    if reply.get("password"):
                        message += tr(" Password required.", " 需要密码。")
                except Exception:
                    message = tr("Copy failed. Check access before retrying.", "复制失败，请先核对权限。")
            else:
                message = tr("Permission revoked.", "已撤销权限。") if action == "revoke" else tr("Permission updated.", "已更新权限。")
            if action == "copy":
                self.status.set_text(message)
            else:
                self.password.set_text("")
                self.load(message)

        share_request(self.path, self.target, command, complete)


class TwoDriveExtension(GObject.GObject, Nautilus.MenuProvider, Nautilus.InfoProvider):
    # Use the synchronous provider entry point. nautilus-python 4.0 passes
    # *handle to update_file_info_full but never assigns a unique operation
    # handle back to Nautilus. IN_PROGRESS can therefore leave a NULL handle
    # and late completions can be rejected or applied to another request.
    # Database work still runs asynchronously; only cache application is sync.

    def get_file_items(self, files):
        if not files:
            return []
        local_paths = []
        for file_info in files:
            location = file_info.get_location()
            path = location.get_path() if location else None
            if path and path not in local_paths:
                local_paths.append(path)
        items = []
        if local_paths:
            item = Nautilus.MenuItem(
                name="TwoDriveCopyPath", label="Copy path",
                tip="Copy the full local path (one per line for multiple selections)",
            )
            item.connect("activate", self.copy_paths, local_paths)
            items.append(item)
        selected = selected_paths(files)
        if not selected:
            return items
        paths = [path for path, _file_info in selected]
        file_infos = [file_info for _path, file_info in selected]
        count = len(paths)

        # Do not act on partial selections, mount roots or cached shortcut
        # resolutions. No filesystem or Graph probes on the menu path.
        if (len(files) == 1 and count == 1 and paths[0] != "/" and local_paths
                and os.path.abspath(local_paths[0]) == mount_dir() + paths[0]):
            item = Nautilus.MenuItem(name="TwoDriveShare", label="TwoDrive Share",
                                     tip="Copy a OneDrive link or manage access")
            item.connect("activate", self.share, paths[0])
            items.append(item)

        actions = [
            ("TwoDriveRelease", "Release space", "release"),
            ("TwoDrivePin", "Always keep on this device", "pin"),
            ("TwoDriveUnpin", "Cancel always keep on this device", "unpin"),
            ("TwoDriveSync", "Sync now", "sync"),
            ("TwoDriveStatus", "View status", "status"),
        ]
        for name, label, action in actions:
            menu_label = f"{label} ({count})" if count > 1 else label
            item = Nautilus.MenuItem(
                name=name,
                label=menu_label,
                tip=f"TwoDrive {menu_label}",
            )
            item.connect("activate", self.activate, action, paths, file_infos)
            items.append(item)
        return items

    def share(self, _item, path):
        try:
            ShareWindow(path)
        except Exception:
            notify("TwoDrive Share", share_text("Could not open the sharing window.", "无法打开分享窗口。"))

    def copy_paths(self, _item, paths):
        try:
            import gi
            gi.require_version("Gdk", "4.0")
            from gi.repository import Gdk
            display = Gdk.Display.get_default()
            if display is None:
                raise RuntimeError("No graphical display is available")
            display.get_clipboard().set("\n".join(paths))
        except Exception as exc:
            log(f"copy path failed: {exc}")
            notify("Copy path failed", str(exc))

    def activate(self, _item, action, paths, file_infos):
        run_action(action, paths, file_infos)

    def update_file_info(self, file_info):
        path = cloud_path(file_info)
        if not path:
            return Nautilus.OperationResult.COMPLETE
        with STATE_LOCK:
            transient = TRANSIENT_STATES.get(path)
            cached = STATUS_CACHE.get(path)
            state = (transient[1] if transient and time.monotonic() - transient[0] < TRANSIENT_TTL
                     else cached[1].get("state", "unknown") if cached else "unknown")
        needs_read = not cached or time.monotonic() - cached[0] >= STATUS_CACHE_TTL
        register_file_info(path, file_info, state, needs_read)
        for emblem in emblems_for_state(state):
            file_info.add_emblem(emblem)
        return Nautilus.OperationResult.COMPLETE


if __name__ == "__main__" and sys.argv[1:] == ["--read-states"]:
    print(json.dumps(db_states_for(json.load(sys.stdin))))
elif __name__ == "__main__" and sys.argv[1:] == ["--resolve-paths"]:
    print(json.dumps({path: cloud_path_from_local_path(path) for path in json.load(sys.stdin)}))
