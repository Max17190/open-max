#!/usr/bin/env python3
"""Run the caller's checks when a turn ends, and refuse the end while one fails.

Open Max starts this through the `turn_end` hook in run-task-checks.toml, in
the project root, with one JSON payload on stdin. `RUN_TASK_DIR` names the
directory of the call: `checks.json` there lists the commands, and each end
of the turn appends one line to `gate.jsonl` beside it. Exit 0 lets the turn
end. Exit 1 refuses the end, and stdout goes to the model as a user message.
"""
import json
import os
from pathlib import Path
import re
import signal
import stat
import subprocess
import sys
import tempfile
import time

# The hook file beside this script grants the gate its time, and the checks
# share that less a margin: one that is still running at the limit is
# reported by name, where the hook's own timeout would say only that the hook
# timed out.
HOOK_FILE = Path(__file__).with_name("run-task-checks.toml")
GATE_SECONDS = int(re.search(r"^timeout_secs = (\d+)$", HOOK_FILE.read_text(), re.M).group(1)) - 10
# Open Max keeps the first 500 characters of a refusal.
REASON_CHARS = 480
TAIL_BYTES = 4096

_running = None  # the check in flight, and whether it leads a session of its own


def stop_running_check():
    """Kill the check in flight, with every process it started when it leads
    a session of its own."""
    check, own_session = _running or (None, False)
    if check is not None and check.poll() is None:
        try:
            if own_session:
                os.killpg(check.pid, signal.SIGKILL)
            else:
                check.kill()
        except ProcessLookupError:
            pass


def run_checks(commands, cwd, seconds=None, own_session=True):
    """Run each command with `sh -c` in `cwd`, and return one record for each.

    `exit` is the command's exit code, or None when it had no result within
    `seconds`, the time all the commands share: it was stopped, or the time
    was spent before it could start. `output_tail` is the end of what it
    printed, stdout and stderr together.

    A command leads a session of its own unless `own_session` is false, so
    that stopping it stops its children. The hook passes false: its checks
    stay in the hook's process group, which Open Max stops as a whole on a
    cancel, on a kill and on the hook's timeout, and whose members it stops
    when the hook has exited.
    """
    global _running
    deadline = None if seconds is None else time.monotonic() + seconds
    records = []
    for command in commands:
        started = time.monotonic()
        code, tail = None, ""
        if deadline is None or started < deadline:
            with tempfile.TemporaryFile() as output:
                check = subprocess.Popen(["sh", "-c", command], cwd=cwd, stdin=subprocess.DEVNULL, stdout=output,
                                         stderr=subprocess.STDOUT, start_new_session=own_session)
                _running = check, own_session
                try:
                    code = check.wait(None if deadline is None else deadline - started)
                except subprocess.TimeoutExpired:
                    stop_running_check()
                    check.wait()
                size = output.seek(0, os.SEEK_END)
                output.seek(max(size - TAIL_BYTES, 0))
                tail = output.read().decode("utf-8", "replace")
        records.append({"command": command, "exit": code, "seconds": round(time.monotonic() - started, 3),
                        "output_tail": tail})
    _running = None
    return records


def refusal(records):
    """What the model reads when the end is refused: each failing check, its
    status and the end of its output, within the characters Open Max keeps."""
    failed = [record for record in records if record["exit"] != 0]
    text = f"Not finished: {len(failed)} of {len(records)} checks failed. Fix the cause, then end the turn again.\n"
    room = (REASON_CHARS - len(text)) // len(failed)
    for record in failed:
        status = "no result within the gate's time" if record["exit"] is None else f"exit {record['exit']}"
        command = record["command"] if len(record["command"]) <= 80 else record["command"][:77] + "..."
        title = f"$ {command} ({status})\n"
        keep = max(room - len(title) - 1, 0)
        tail = record["output_tail"].strip()
        text += title + (tail[-keep:] + "\n" if keep and tail else "")
    return text[:REASON_CHARS]


def validate_task_dir(raw_dir):
    """Verify RUN_TASK_DIR is an absolute, user-owned, mode-0700 non-symlink directory."""
    if not isinstance(raw_dir, str) or not raw_dir or not os.path.isabs(raw_dir):
        raise ValueError("RUN_TASK_DIR must be an absolute path")
    st = os.lstat(raw_dir)
    if stat.S_ISLNK(st.st_mode) or not stat.S_ISDIR(st.st_mode):
        raise ValueError("RUN_TASK_DIR must be a real directory, not a symlink")
    if st.st_uid != os.geteuid():
        raise PermissionError("RUN_TASK_DIR must be owned by the current user")
    if stat.S_IMODE(st.st_mode) != 0o700:
        raise PermissionError("RUN_TASK_DIR must have mode 0700 (not group/world accessible)")
    return Path(raw_dir)


def read_checks(call):
    """Read checks.json without following symlinks, verifying ownership and regular file type."""
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0)
    fd = os.open(str(call / "checks.json"), flags)
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode) or st.st_uid != os.geteuid():
            raise PermissionError("checks.json must be a user-owned regular file")
        with os.fdopen(fd, "r", encoding="utf-8") as handle:
            fd = None
            commands = json.load(handle)
    finally:
        if fd is not None:
            os.close(fd)
    if not isinstance(commands, list) or not all(isinstance(cmd, str) for cmd in commands):
        raise ValueError("checks.json must contain a list of command strings")
    return commands


def append_gate_log(call, record):
    """Append one gate verdict line to gate.jsonl without following symlinks."""
    flags = os.O_WRONLY | os.O_CREAT | os.O_APPEND | getattr(os, "O_NOFOLLOW", 0)
    fd = os.open(str(call / "gate.jsonl"), flags, 0o600)
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode) or st.st_uid != os.geteuid():
            raise PermissionError("gate.jsonl must be a user-owned regular file")
        with os.fdopen(fd, "w", encoding="utf-8") as log:
            fd = None
            log.write(json.dumps(record) + "\n")
    finally:
        if fd is not None:
            os.close(fd)


def main():
    payload = json.loads(sys.stdin.readline())
    call = validate_task_dir(os.environ["RUN_TASK_DIR"])
    records = run_checks(read_checks(call), os.getcwd(), GATE_SECONDS, own_session=False)
    passed = all(record["exit"] == 0 for record in records)
    append_gate_log(call, {"session_id": payload["session_id"], "continuation": payload["continuation"],
                           "blockable": payload["blockable"], "stop_reason": payload["stop_reason"],
                           "passed": passed, "checks": records})
    if not passed:
        sys.stdout.write(refusal(records))
    return 0 if passed else 1


if __name__ == "__main__":
    sys.exit(main())
