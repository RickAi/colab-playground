"""Stand-in for google-colab-cli's `colab_cli.commands.automation`, for the drive wrapper.

Only `drivemount` is here, built like the real one: its hook reads `show_drive_auth_url`, `open`
and `sys.stdin` from this module when it runs, which is what the wrapper replaces, and its runtime
gets no kernel, which the wrapper fills in. A simulated kernel stands in for `drive.mount`: it asks
for the consent and mounts once it gets it, or ends with the error it was answered. Whether the
user allowed access is the server knob `drive_consent`; what the kernel was answered, and which
kernel it was (`null` for one the CLI would start), is kept with the runtime in the fake state.
Models google-colab-cli 0.8.1 by default (reporting propagation failure and sending an empty reply);
set `drive_legacy_no_reply` for 0.8.0's silent no-reply behavior.
"""

import sys
import time

import fake_common as fc

CONSENT_URL = "https://accounts.google.com/o/oauth2/auth?client_id=fake-drive&scope=drive"

# The request the kernel sends, and the answer it waits for.
REQUEST_HEADER = {"msg_id": "request-1", "msg_type": "colab_request"}
REQUEST_ID = 7


def _note(key):
    """Sets `key` in the fake server state, for a test to see."""
    s = fc.server()
    s[key] = True
    fc.save_server(s)


def show_drive_auth_url(uri):
    sys.stdout.write("\n[colab] REQUIRED: Google Drive Authorization needed.\nPlease visit:\n\n%s\n\n" % uri)
    sys.stdout.flush()
    return False


class _Session:
    def msg(self, msg_type, content):
        return {"header": {"msg_type": msg_type}, "content": content}


class _StdinChannel:
    def __init__(self):
        self.sent = []

    def send(self, message):
        self.sent.append(message)


class _KernelClient:
    def __init__(self):
        self.session = _Session()
        self.stdin_channel = _StdinChannel()


class ColabRuntime:
    """The runtime's kernel; `drive` is the runtime's record of its Drive in the fake state."""

    def __init__(self, url, token, session_name=None, history=None, kernel_id=None, session_id=None,
                 on_kernel_started=None, on_session_started=None, drive=None):
        self.session_name = session_name
        self.kernel_id = kernel_id
        self.drive = drive
        self.colab_request_hook = None

    def execute_code(self, code, allow_stdin=False, timeout=None):
        """`drive.mount`, which asks for the consent even when Drive is mounted already."""
        client = _KernelClient()
        request = {"msg_type": "colab_request", "header": REQUEST_HEADER,
                   "metadata": {"colab_msg_id": REQUEST_ID},
                   "content": {"request": {"authType": "dfs_ephemeral"}}}
        if self.colab_request_hook:
            try:
                self.colab_request_hook(request, client)
            except Exception:  # noqa: BLE001
                # The real client logs a failing hook and goes on.
                pass
        answers = [
            m["content"]["value"]
            for m in client.stdin_channel.sent
            if m.get("parent_header") == REQUEST_HEADER
            and m["content"]["value"].get("colab_msg_id") == REQUEST_ID
        ]
        answer = answers[0] if answers else None
        self.drive.setdefault("answers", []).append(
            None if answer is None else ("error" if "error" in answer else "ok"))
        self.drive.setdefault("kernels", []).append(self.kernel_id)
        if answer is not None and "error" in answer:
            return [{"output_type": "error", "ename": "MessageError", "evalue": answer["error"],
                     "traceback": ["MessageError: %s" % answer["error"]]}]
        if self.drive.get("mounted"):
            return [{"text": "Drive already mounted at /content/drive; to attempt to forcibly remount, "
                             "call drive.mount(\"/content/drive\", force_remount=True).\n"}]
        if answer is None:
            # Unanswered, the real kernel waits two minutes and mounts without the consent.
            return [{"output_type": "error", "ename": "ValueError", "evalue": "mount failed",
                     "traceback": ["ValueError: mount failed"]}]
        # Mounting takes a while; `drive_mount_hold` stretches that time for a test.
        end = time.time() + 60
        while fc.knob("drive_mount_hold") and time.time() < end:
            time.sleep(0.05)
        self.drive["mounted"] = True
        return [{"text": "Mounted at /content/drive\n"}]


def _send_colab_reply(wsclient, deserialize_msg, msg_id):
    reply = wsclient.session.msg(
        "input_reply", {"value": {"type": "colab_reply", "colab_msg_id": msg_id}})
    if "header" in deserialize_msg:
        reply["parent_header"] = deserialize_msg["header"]
    wsclient.stdin_channel.send(reply)


def _report_propagation_failure(history, session_name, status, body, data=None):
    sys.stdout.write("[colab] Error propagating: %s %s\n" % (status, body))


def run_automation(name, op, code, allow_stdin=False, path=None, timeout=None, drive=None):
    runtime = ColabRuntime("https://proxy.invalid", "proxy-token", session_name=name, drive=drive)

    def drivefs_hook(deserialize_msg, wsclient):
        content = deserialize_msg.get("content", {})
        if content.get("request", {}).get("authType") != "dfs_ephemeral":
            return False
        msg_id = deserialize_msg.get("metadata", {}).get("colab_msg_id")
        if not fc.knob("drive_consent"):
            show_drive_auth_url(CONSENT_URL)
            sys.stdout.write("Press Enter after you have granted access... ")
            sys.stdout.flush()
            try:
                with open("/dev/tty") as tty:
                    tty.readline()
            except (FileNotFoundError, OSError, IOError):
                try:
                    sys.stdin.readline()
                except Exception:  # noqa: BLE001
                    try:
                        input()
                    except Exception:  # noqa: BLE001
                        pass
        # `drive_handover_hold` stops here for a test, which sees it held and let go.
        if fc.knob("drive_handover_hold"):
            _note("drive_handover_held")
            end = time.time() + 60
            while fc.knob("drive_handover_hold") and time.time() < end:
                time.sleep(0.05)
            _note("drive_handover_resumed")
        sys.stdout.write("[colab] Authorizing VM...\n")
        if fc.knob("drive_consent"):
            sys.stdout.write("[colab] Credentials propagated. Resuming mount...\n")
            _send_colab_reply(wsclient, deserialize_msg, msg_id)
        else:
            if fc.knob("drive_legacy_no_reply"):
                sys.stdout.write('[colab] Error propagating: 403 {"success": false}\n')
            else:
                _report_propagation_failure(None, name, 403, '{"success": false}')
                _send_colab_reply(wsclient, deserialize_msg, msg_id)
        return True

    runtime.colab_request_hook = drivefs_hook
    for out in runtime.execute_code(code, allow_stdin=allow_stdin, timeout=timeout):
        if "text" in out:
            sys.stdout.write(out["text"])
        else:
            sys.stderr.write("".join(out["traceback"]) + "\n")
    sys.stdout.flush()


def drivemount(session, drive):
    """`colab drivemount -s SESSION`, with the runtime's Drive record from the fake state."""
    code = "from google.colab import drive\ndrive.mount('/content/drive')"
    sys.stdout.write("[colab] Mounting Google Drive to '/content/drive' on %s...\n" % session)
    run_automation(session, "drivemount", code, allow_stdin=True, path="/content/drive",
                   timeout=600, drive=drive)
