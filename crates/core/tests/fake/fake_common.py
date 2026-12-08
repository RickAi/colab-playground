"""Shared state for the fake Colab toolchain used by the core's integration tests.

Everything lives under the directory named by ``CPG_FAKE_STATE`` (a test's
temporary directory). Nothing here ever imports the real ``keyring``,
``google-auth`` or ``colab_cli``: the fake interpreter installs stand-ins for
those modules in ``sys.modules`` before running the real account helper, the
tunnel's real proxy guard or the real Drive wrapper.

Files:
  keyring.json   {"<service>\\u0000<user>": "<value>"}  (fake OS keyring)
  server.json    accounts, their balances and assignments, and test knobs
  calls.jsonl    one line per fake ``colab`` invocation (argv)
  helper_calls.jsonl  one line per account-helper operation (op, args)

Fake identities: account ``alice`` has the token
``{"token": "fake-access-alice", "refresh_token": "rt-alice", ...}`` and the
email ``alice@example.com``.
"""

import json
import os
import sys
import time
import types

# Never resolve third-party packages (a real keyring, google-auth or colab_cli)
# from the system interpreter.
sys.path[:] = [p for p in sys.path if "site-packages" not in p and "dist-packages" not in p]

STATE = os.environ.get("CPG_FAKE_STATE")
if not STATE or not os.path.isdir(STATE):
    sys.stderr.write("fake toolchain: CPG_FAKE_STATE is not set to a directory\n")
    sys.exit(97)

KEYRING = os.path.join(STATE, "keyring.json")
SERVER = os.path.join(STATE, "server.json")

DEFAULT_KNOBS = {
    "deny": [],                     # accelerators that get HTTP 400
    "no_answer": [],                # accelerators whose `new` never gets an answer
    "no_answer_hangs": False,       # ...and waits on (else: exits with the read timeout)
    "unavailable": {},              # accelerator -> requests still answered "no free machine" (HTTP 503)
    "a100_sequence": [40960, 81920],  # VRAM of successive A100 allocations
    "login_name": "bob",            # account minted by a successful login
    "good_code": "good-code",       # the only accepted authorisation code
    "plugin_fail_stage": None,      # plugin runs fail at this stage
    "plugin_stages": ["detect", "plan", "download", "server", "warmup"],
    "plugin_log_backlog": 0,        # lines a plugin run writes on top of the one read by each poll
    "plugin_log_skipped": 0,        # bytes the first poll of a plugin run reports as left out
    "kernel_restarted": False,      # the kernel lost the secrets the launcher kept for the polls
    "ssh_busy": False,              # proxy-mode answers HTTP 429
    "stop_hold": False,             # `stop` waits while set, before it ends the session
    "proxy_record_pruned": False,   # `ssh --proxy-mode` finds its session's record gone
    "watchdog_start_fails": False,  # a started watchdog exits at once
    "keyring_locked": False,        # keyring reads fail
    "helper_fails": [],             # account-helper operations that exit at once with status 1
    "cli_api_broken": False,        # colab_cli cannot be imported
    "drive_consent": False,         # the user allowed access to Google Drive (fake_automation)
    "drive_legacy_no_reply": False, # 0.8.0 behavior: leave kernel unanswered on propagation failure
    "drive_handover_hold": False,   # handing the Drive consent over waits while set
    "drive_mount_hold": False,      # a Drive mount waits while set, once it has the consent
    "keyring_during_refresh": None,  # {"<service>\u0000<user>": value or null}, applied by the next token refresh
}


def _read(path, default):
    try:
        with open(path) as fh:
            text = fh.read()
        return json.loads(text) if text.strip() else default
    except FileNotFoundError:
        return default


def _write(path, value):
    tmp = path + ".tmp.%d" % os.getpid()
    with open(tmp, "w") as fh:
        json.dump(value, fh, indent=1, sort_keys=True)
    os.replace(tmp, path)


def server():
    s = _read(SERVER, {})
    s.setdefault("accounts", {})
    s.setdefault("knobs", {})
    for k, v in DEFAULT_KNOBS.items():
        s["knobs"].setdefault(k, v)
    s.setdefault("counter", 0)
    s.setdefault("runs", {})
    return s


def save_server(s):
    _write(SERVER, s)


def knob(name):
    return server()["knobs"].get(name, DEFAULT_KNOBS.get(name))


def helper_op(op, args):
    """Records an account-helper operation in helper_calls.jsonl; one named in the `helper_fails`
    knob then exits at once, before the helper runs."""
    # Re-sync fake modules so mid-test knob flips (e.g. `cli_api_broken`) take effect in a
    # persistent helper process too.
    install_fake_modules()
    with open(os.path.join(STATE, "helper_calls.jsonl"), "a") as fh:
        fh.write(json.dumps({"op": op, "args": args, "pid": os.getpid()}) + "\n")
    if op in knob("helper_fails"):
        sys.exit(1)


def token_for(name):
    return json.dumps({
        "token": "fake-access-" + name,
        "refresh_token": "rt-" + name,
        "client_id": "fake-client",
        "client_secret": "fake-secret",
        "token_uri": "https://oauth2.googleapis.com/token",
    })


def account_of_token(raw):
    try:
        t = json.loads(raw) if isinstance(raw, str) else raw
        tok = t.get("token") or ""
        if tok.startswith("fake-access-"):
            return tok[len("fake-access-"):]
        rt = t.get("refresh_token") or ""
        return rt[3:] if rt.startswith("rt-") else None
    except Exception:  # noqa: BLE001
        return None


def kr_all():
    return _read(KEYRING, {})


def kr_get(service, user):
    return kr_all().get(service + "\0" + user)


def kr_set(service, user, value):
    values = kr_all()
    values[service + "\0" + user] = value
    _write(KEYRING, values)


def kr_delete(service, user):
    values = kr_all()
    key = service + "\0" + user
    if key not in values:
        return False
    del values[key]
    _write(KEYRING, values)
    return True


def land_keyring_changes():
    """Another process (a switch, an add, a removal) writing the keyring
    while a token refresh is on the wire."""
    s = server()
    changes = s["knobs"].get("keyring_during_refresh")
    if not changes:
        return
    s["knobs"]["keyring_during_refresh"] = None
    save_server(s)
    values = kr_all()
    for key, value in changes.items():
        if value is None:
            values.pop(key, None)
        else:
            values[key] = value
    _write(KEYRING, values)


def slot_account():
    raw = kr_get("google-colab-cli", "oauth_token")
    return account_of_token(raw) if raw else None


def account_state(s, name):
    return s["accounts"].setdefault(name, {"balance": 100.0, "assignments": {}})


RATES = {"NONE": 0.08, "T4": 1.76, "L4": 4.82, "G4": 8.2, "A100": 11.77, "H100": 18.3, "V5E1": 3.9, "V6E1": 6.4}


def usage_of(s, name):
    a = account_state(s, name)
    rate = sum(RATES.get(x["accelerator"], 1.0) for x in a["assignments"].values())
    return {"currentBalance": a["balance"], "consumptionRateHourly": rate, "assignmentsCount": len(a["assignments"])}


def allocate(s, name, session, acc, high_mem):
    s["counter"] += 1
    ep = "gpu-%s-s-%04d" % (acc.lower(), s["counter"]) if acc != "NONE" else "m-s-%04d" % s["counter"]
    vram = {"T4": 15360, "L4": 23034, "G4": 97887, "H100": 81559}.get(acc)
    if acc == "A100":
        seq = s["knobs"]["a100_sequence"]
        idx = s.setdefault("a100_count", 0)
        vram = seq[min(idx, len(seq) - 1)]
        s["a100_count"] = idx + 1
    variant = "GPU" if acc in ("T4", "L4", "G4", "A100", "H100") else ("TPU" if acc.startswith("V") else "DEFAULT")
    account_state(s, name)["assignments"][ep] = {
        "accelerator": acc, "variant": variant, "shape": "HIGH_RAM" if high_mem else "STANDARD",
        "vram": vram, "created": time.time(), "session": session,
    }
    return ep


# ------------------------------------------------------------- fake colab_cli


class _Named:
    def __init__(self, name):
        self.name = name
        self.value = name


class _Assignment:
    def __init__(self, endpoint, a):
        self.endpoint = endpoint
        self.accelerator = _Named(a["accelerator"])
        self.variant = _Named(a.get("variant", "GPU"))
        self.machine_shape = _Named(a.get("shape", "STANDARD"))
        # A host shaped like a real one; the token must never reach the app.
        self.runtime_proxy_info = types.SimpleNamespace(
            url=a.get("proxy_url", "https://8080-%s-b.us-west1.prod.r.colab.dev" % endpoint),
            token="fake-proxy-token",
        )


class ColabRequestError(Exception):
    def __init__(self, status):
        super().__init__("HTTP %d" % status)
        self.response = types.SimpleNamespace(status_code=status)


class Prod:
    pass


class Client:
    """`colab_cli.client.Client`, for the account helper and the fake CLI alike."""

    def __init__(self, env, session, name=None):
        # The helper passes an authorised session; the fake CLI, its signed-in account.
        self.name = name or account_of_token({"token": session.creds.token})

    def list_assignments(self):
        a = account_state(server(), self.name)
        return [_Assignment(ep, x) for ep, x in a["assignments"].items()]

    def unassign(self, endpoint):
        s = server()
        a = account_state(s, self.name)
        if endpoint not in a["assignments"]:
            raise ColabRequestError(404)
        del a["assignments"][endpoint]
        save_server(s)

    def assign(self, session, accelerator, high_mem=False):
        """The fake CLI's only way to allocate a runtime, as the real `assign` is the real CLI's
        (which takes a notebook hash and the runtime's shape instead of a session name)."""
        s = server()
        ep = allocate(s, self.name, session, accelerator, high_mem)
        save_server(s)
        return ep


def run_cli():
    """`colab_cli.cli.main`: runs the fake `colab`, which the fixture installs next to this file,
    in this process with the current `sys.argv`."""
    import runpy  # noqa: PLC0415

    runpy.run_path(os.path.join(os.path.dirname(os.path.abspath(__file__)), "colab"), run_name="__main__")


# The session records of the fake `colab` running in this process (its `--config`), which it sets.
CLI_STATE_FILE = None


class _SessionStore:
    """`colab_cli.common.state.store`: the session records of the fake `colab` in this process."""

    def get(self, name):
        try:
            with open(CLI_STATE_FILE) as fh:
                record = json.load(fh).get(name)
        except (OSError, TypeError, ValueError):
            return None
        return None if record is None else types.SimpleNamespace(**record)


class _CliState:
    store = _SessionStore()


# ---------------------------------------------------------------- fake modules


class _FakeKeyringBackend:
    priority = 1


def install_fake_modules():
    """Stand-ins for keyring, google-auth, requests, colab_cli.client, colab_cli.cli,
    colab_cli.common and colab_cli.commands.automation."""

    errors = types.ModuleType("keyring.errors")

    class KeyringError(Exception):
        pass

    class PasswordDeleteError(KeyringError):
        pass

    class KeyringLocked(KeyringError):
        pass

    errors.KeyringError = KeyringError
    errors.PasswordDeleteError = PasswordDeleteError
    errors.KeyringLocked = KeyringLocked

    keyring = types.ModuleType("keyring")
    keyring.errors = errors

    def get_password(service, user):
        if knob("keyring_locked"):
            raise KeyringLocked("locked")
        return kr_get(service, user)

    def set_password(service, user, value):
        if knob("keyring_locked"):
            raise KeyringLocked("locked")
        kr_set(service, user, value)

    def delete_password(service, user):
        if not kr_delete(service, user):
            raise PasswordDeleteError("missing")

    keyring.get_password = get_password
    keyring.set_password = set_password
    keyring.delete_password = delete_password
    keyring.get_keyring = lambda: _FakeKeyringBackend()

    google = types.ModuleType("google")
    oauth2 = types.ModuleType("google.oauth2")
    credentials = types.ModuleType("google.oauth2.credentials")
    auth = types.ModuleType("google.auth")
    transport = types.ModuleType("google.auth.transport")
    treq = types.ModuleType("google.auth.transport.requests")

    class Credentials:
        def __init__(self, info):
            self.info = dict(info)
            self.token = info.get("token")
            self.refresh_token = info.get("refresh_token")

        @classmethod
        def from_authorized_user_info(cls, info):
            return cls(info)

        @property
        def valid(self):
            return bool(self.token) and not self.info.get("expired")

        def refresh(self, request):
            if not (self.refresh_token or "").startswith("rt-"):
                raise RuntimeError("RefreshError")
            land_keyring_changes()
            self.token = "fake-access-" + self.refresh_token[3:]
            self.info["token"] = self.token
            self.info.pop("expired", None)

        def to_json(self):
            return json.dumps(self.info)

    class Request:
        pass

    class Response:
        def __init__(self, status, payload, text=None):
            self.status_code = status
            self._payload = payload
            self.text = text if text is not None else json.dumps(payload)

        def json(self):
            return self._payload

    class AuthorizedSession:
        def __init__(self, creds):
            self.creds = creds

        def get(self, url, headers=None, params=None, timeout=None):
            name = account_of_token({"token": self.creds.token})
            if not url.endswith("/tun/m/ccu-info") or not name:
                return Response(404, {})
            return Response(200, None, ")]}'\n" + json.dumps(usage_of(server(), name)))

    credentials.Credentials = Credentials
    treq.Request = Request
    treq.AuthorizedSession = AuthorizedSession
    google.oauth2 = oauth2
    google.auth = auth
    oauth2.credentials = credentials
    auth.transport = transport
    transport.requests = treq

    requests = types.ModuleType("requests")

    def req_get(url, params=None, timeout=None, **_):
        token = (params or {}).get("access_token", "")
        if url.endswith("/tokeninfo") and token.startswith("fake-access-"):
            name = token[len("fake-access-"):]
            return Response(200, {"email": name + "@example.com", "expires_in": "3599", "scope": "openid"})
        return Response(400, {"error": "invalid_token"})

    requests.get = req_get

    modules = {
        "keyring": keyring,
        "keyring.errors": errors,
        "google": google,
        "google.oauth2": oauth2,
        "google.oauth2.credentials": credentials,
        "google.auth": auth,
        "google.auth.transport": transport,
        "google.auth.transport.requests": treq,
        "requests": requests,
    }

    if knob("cli_api_broken"):
        # `None` in sys.modules makes `import colab_cli` raise ImportError, so
        # a real installation can never be picked up instead.
        for name in ("colab_cli", "colab_cli.client", "colab_cli.cli", "colab_cli.common",
                     "colab_cli.commands", "colab_cli.commands.automation"):
            modules[name] = None
    else:
        colab_cli = types.ModuleType("colab_cli")
        client = types.ModuleType("colab_cli.client")
        client.Client = Client
        client.Prod = Prod
        cli = types.ModuleType("colab_cli.cli")
        cli.main = run_cli
        common = types.ModuleType("colab_cli.common")
        common.state = _CliState()
        commands = types.ModuleType("colab_cli.commands")
        commands.automation = _load_automation()
        colab_cli.client = client
        colab_cli.cli = cli
        colab_cli.common = common
        colab_cli.commands = commands
        modules["colab_cli"] = colab_cli
        modules["colab_cli.client"] = client
        modules["colab_cli.cli"] = cli
        modules["colab_cli.common"] = common
        modules["colab_cli.commands"] = commands
        modules["colab_cli.commands.automation"] = commands.automation

    sys.modules.update(modules)


def _load_automation():
    """`fake_automation.py` as `colab_cli.commands.automation`: a module of its own, as the real one
    is, so what the drive wrapper replaces in it is what its functions read."""
    import importlib.util  # noqa: PLC0415

    path = os.path.join(os.path.dirname(os.path.abspath(__file__)), "fake_automation.py")
    spec = importlib.util.spec_from_file_location("colab_cli.commands.automation", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module
