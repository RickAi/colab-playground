#!/usr/bin/env python3
"""Notebook job worker for Colab Playground (runs on the Colab VM).

Started detached by the host. Steps: download the notebook -> set the
parameters -> run its code cells in order in a fresh kernel, copying what they
print to the run log and saving the executed notebook after every cell, as
/content/outputs/<name>.executed.ipynb -> write an HTML copy next to it ->
serve /content/outputs on the results port -> report ``ready`` -> keep
serving until the session stops.

Protocol (see docs/PLUGINS.md):
  * inputs arrive as ``PLUGIN_INPUT_<ID>``, the optional Hugging Face token
    for the notebook as the secret input ``hf_token``;
  * progress is written atomically to ``$PLUGIN_STATUS_FILE``;
  * running cells, and downloads from the results server while they last,
    touch ``$PLUGIN_HEARTBEAT`` (read by the VM watchdog). A finished job
    that nobody downloads from does not, so the idle stop still fires.

Uses only what a Colab runtime already has: nbformat, nbclient, the
``python3`` kernel and nbconvert (for the HTML copy).

Also usable locally for the parts that need no kernel:
    python3 worker.py --self-test
"""

import ast
import functools
import http.server
import json
import keyword
import math
import os
import re
import signal
import sys
import threading
import time
import urllib.parse
import urllib.request

E = os.environ.get
RUN_DIR = E("PLUGIN_RUN_DIR", "/root/.colab-playground/runs/manual")
STATUS_FILE = E("PLUGIN_STATUS_FILE", os.path.join(RUN_DIR, "status.json"))
HEARTBEAT = E("PLUGIN_HEARTBEAT", "")
WORKDIR = "/content"  # where Colab runs a notebook; notebooks assume it
OUTPUTS = "/content/outputs"  # the manifest's [[keep]] path, served on the results port
MAX_NOTEBOOK_BYTES = 100 * 1024 * 1024

NOTEBOOK = E("PLUGIN_INPUT_NOTEBOOK", "").strip()
PARAMETERS = E("PLUGIN_INPUT_PARAMETERS", "").strip()
PORT = int(float(E("PLUGIN_INPUT_PORT", "8001") or 8001))
HF_TOKEN = E("PLUGIN_INPUT_HF_TOKEN", "")
SECRETS = [s for s in (HF_TOKEN,) if s]
_current_stage = ["fetch"]
_client = [None]  # the NotebookClient while cells run, for SIGTERM


def redact(text):
    for s in SECRETS:
        if len(s) >= 4:
            text = text.replace(s, "***")
    return text


def shorten(text, limit):
    """The first `limit` characters of `text`, with the secrets hidden first:
    a secret cut in two is no longer recognised, here or by the host."""
    return redact(text)[:limit]


def status(state, stage=None, message="", progress=None, outputs=None):
    if stage:
        _current_stage[0] = stage
    doc = {"state": state, "stage": _current_stage[0], "message": redact(message)}
    if progress is not None:
        doc["progress"] = max(0.0, min(1.0, float(progress)))
    if outputs is not None:
        doc["outputs"] = outputs
    print("[%s] %s/%s: %s" % (time.strftime("%H:%M:%S"), state, doc["stage"], doc["message"]), flush=True)
    tmp = STATUS_FILE + ".tmp"
    with open(tmp, "w") as fh:
        json.dump(doc, fh)
    os.replace(tmp, STATUS_FILE)


def fail(message):
    status("failed", message=message)
    sys.exit(1)


def touch_heartbeat():
    if not HEARTBEAT:
        return
    try:
        os.makedirs(os.path.dirname(HEARTBEAT), exist_ok=True)
        with open(HEARTBEAT, "a"):
            pass
        os.utime(HEARTBEAT, None)
    except OSError:
        pass


def heartbeat_until(event, every=30):
    def loop():
        while not event.wait(every):
            touch_heartbeat()
    touch_heartbeat()
    threading.Thread(target=loop, daemon=True).start()


def write_atomic(path, data):
    tmp = path + ".tmp"
    with open(tmp, "wb") as fh:
        fh.write(data)
    os.replace(tmp, path)


def duration(seconds):
    seconds = int(seconds)
    if seconds >= 3600:
        return "%dh %02dm" % (seconds // 3600, seconds % 3600 // 60)
    if seconds >= 60:
        return "%dm %02ds" % (seconds // 60, seconds % 60)
    return "%ds" % seconds


# ------------------------------------------------------------- the notebook


def notebook_url(link):
    """The address that serves the file behind `link`: links copied from
    GitHub, Hugging Face, Google Drive or "Open in Colab" name a page."""
    parts = urllib.parse.urlsplit(link)
    host = (parts.hostname or "").lower()
    if parts.scheme.lower() != "https" or not host:
        raise ValueError("the notebook link must start with https://")
    segs = [s for s in parts.path.split("/") if s]

    def raw_github(owner, repo, rest):
        return "https://raw.githubusercontent.com/%s/%s/%s" % (owner, repo, "/".join(rest))

    def drive(file_id):
        return "https://drive.google.com/uc?export=download&id=" + urllib.parse.quote(file_id, safe="")

    if host == "colab.research.google.com":
        if len(segs) >= 6 and segs[0] == "github" and segs[3] == "blob":
            return raw_github(segs[1], segs[2], segs[4:])
        if len(segs) >= 2 and segs[0] == "drive":
            return drive(segs[1])
        raise ValueError("this Colab link names no notebook on GitHub or Google Drive")
    if host == "github.com" and len(segs) >= 5 and segs[2] in ("blob", "raw"):
        return raw_github(segs[0], segs[1], segs[3:])
    if host == "huggingface.co":
        # A file's page is <repo>/blob/<revision>/<path>, where the repo is
        # owner/name (after datasets/ or spaces/ for those) or, for the oldest
        # models, a name alone. The marker is found by its place, since an
        # owner or a repo can be called "blob" too.
        first = 1 if segs[:1] in (["datasets"], ["spaces"]) else 0
        for at in (first + 2, first + 1):
            if len(segs) > at + 2 and segs[at] in ("blob", "resolve", "raw"):
                if segs[at] == "blob":
                    segs[at] = "resolve"
                    return urllib.parse.urlunsplit(("https", host, "/" + "/".join(segs), parts.query, ""))
                break
    if host == "drive.google.com":
        if len(segs) >= 3 and segs[:2] == ["file", "d"]:
            return drive(segs[2])
        file_id = urllib.parse.parse_qs(parts.query).get("id", [""])[0]
        if segs == ["open"] and file_id:
            return drive(file_id)
    return urllib.parse.urlunsplit(("https", parts.netloc, parts.path, parts.query, ""))


class Redirects(urllib.request.HTTPRedirectHandler):
    """Follows only redirects to https, so nobody on the way can swap the
    notebook, and sends the Hugging Face token again only to huggingface.co."""

    def __init__(self, token=""):
        self.token = token

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        target = urllib.parse.urlsplit(newurl)
        if target.scheme.lower() != "https":
            raise ValueError("the link redirected to an address that is not https: %s" % shown_url(newurl))
        new = super().redirect_request(req, fp, code, msg, headers, newurl)
        if new is not None and self.token and target.hostname == "huggingface.co":
            new.add_unredirected_header("Authorization", "Bearer " + self.token)
        return new


def shown_url(url):
    """`url` without what may be a credential: the user part and the query
    of a signed link."""
    parts = urllib.parse.urlsplit(url)
    return urllib.parse.urlunsplit((parts.scheme, parts.netloc.rsplit("@", 1)[-1], parts.path, "", ""))


def download(url):
    req = urllib.request.Request(url, headers={"User-Agent": "colab-playground-notebook-job"})
    if HF_TOKEN and urllib.parse.urlsplit(url).hostname == "huggingface.co":
        # Unredirected: a redirect to another host does not take the token along.
        req.add_unredirected_header("Authorization", "Bearer " + HF_TOKEN)
    with urllib.request.build_opener(Redirects(HF_TOKEN)).open(req, timeout=60) as r:
        data = r.read(MAX_NOTEBOOK_BYTES + 1)
    if len(data) > MAX_NOTEBOOK_BYTES:
        raise ValueError("the notebook is larger than %d MB" % (MAX_NOTEBOOK_BYTES // 2**20))
    return data


def parse_notebook(data):
    import nbformat

    try:
        nb = nbformat.reads(data.decode("utf-8-sig"), as_version=4)
    except Exception:  # noqa: BLE001
        if data.lstrip()[:15].lower().startswith((b"<!doctype", b"<html")):
            raise ValueError("the link returned a web page, not a notebook: link to the .ipynb file itself, "
                             "and share a notebook on Google Drive with \"Anyone with the link\"") from None
        raise ValueError("the link did not return a notebook (.ipynb)") from None
    # Cell ids, as nbformat 4.5 has them, so a cell added here is valid in the saved copy.
    return nbformat.v4.upgrade(nb)


def notebook_name(url, metadata):
    """The file name for the executed copy: the link's, else the one Colab
    keeps in the notebook, else "notebook.ipynb"."""
    name = urllib.parse.unquote(urllib.parse.urlsplit(url).path.rsplit("/", 1)[-1])
    if not name.lower().endswith(".ipynb"):
        name = str((metadata.get("colab") or {}).get("name") or "")
    stem = name[:-6] if name.lower().endswith(".ipynb") else name
    stem = re.sub(r"[^\w.-]+", "_", stem).strip("._")
    return (stem or "notebook") + ".ipynb"


# ------------------------------------------------------------- parameters

# A Colab form field: `epochs = 3  # @param {type:"integer"}`.
FORM_FIELD = re.compile(r"^(?P<indent>[ \t]*)(?P<name>[^\W\d]\w*)[ \t]*=[ \t]*(?P<value>.*?)[ \t]*"
                        r"(?P<comment>#[ \t]*@param\b.*)$")


def parse_parameters(text):
    if not text:
        return {}
    try:
        value = json.loads(text)
    except ValueError as exc:
        raise ValueError("the parameters are not valid JSON (%s)" % getattr(exc, "msg", exc)) from None
    if not isinstance(value, dict):
        raise ValueError("the parameters must be a JSON object, such as {\"epochs\": 3}")
    bad = [k for k in value if not k.isidentifier() or keyword.iskeyword(k)]
    if bad:
        raise ValueError("not a Python variable name: %s" % ", ".join(bad))
    odd = [k for k, v in value.items() if not finite(v)]
    if odd:
        raise ValueError("NaN, Infinity and numbers too large for a float cannot be set: %s" % ", ".join(odd))
    return value


def finite(value):
    """Whether every number in `value` can be written as Python: JSON's NaN and
    Infinity, and numbers too large for a float, would come out as `nan` and
    `inf`, which a fresh kernel does not know."""
    todo = [value]
    while todo:
        v = todo.pop()
        if isinstance(v, float) and not math.isfinite(v):
            return False
        if isinstance(v, dict):
            todo.extend(v.values())
        elif isinstance(v, list):
            todo.extend(v)
    return True


def cell_source(cell):
    src = cell.get("source", "")
    return "".join(src) if isinstance(src, list) else src


def cell_tags(cell):
    return (cell.get("metadata") or {}).get("tags") or []


def set_parameters(cells, params, new_cell):
    """Sets `params` in the notebook's `cells`: each value replaces the default
    of the Colab form fields with its name; the rest go into a new cell (made
    by `new_cell(source)`) after the cell tagged ``parameters``, or at the top.
    A cell that an earlier papermill run injected is dropped either way, as
    papermill does, since it could set a form field's name again after the
    form. Returns the names set in form fields and the names set in the new
    cell."""
    in_form = set()
    for cell in cells:
        if cell.get("cell_type") != "code":
            continue
        lines = cell_source(cell).split("\n")
        changed = False
        for i, line in enumerate(lines):
            m = FORM_FIELD.match(line)
            if m and m.group("name") in params:
                name = m.group("name")
                try:
                    ast.parse(m.group("value"), mode="eval")
                except SyntaxError:
                    # Only the line would be replaced, leaving the rest of the value behind.
                    raise ValueError("the form field %s goes on past its line, so it cannot be set: "
                                     "change it in the notebook" % name) from None
                lines[i] = "%s%s = %r  %s" % (m.group("indent"), name, params[name], m.group("comment"))
                in_form.add(name)
                changed = True
        if changed:
            cell["source"] = "\n".join(lines)
    rest = [k for k in params if k not in in_form]
    cells[:] = [c for c in cells if "injected-parameters" not in cell_tags(c)]
    if rest:
        at = next((i + 1 for i, c in enumerate(cells) if "parameters" in cell_tags(c)), 0)
        cells.insert(at, new_cell("# Parameters\n" + "\n".join("%s = %r" % (k, params[k]) for k in rest)))
    return sorted(in_form), rest


# ------------------------------------------------------------- the run log

ANSI = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]")


class Echo:
    """Copies one output stream of the notebook to the run log. A progress bar
    redraws its line with \\r many times a second: of such a line only the
    latest state is copied, at most every `every` seconds, and in full once it
    ends."""

    def __init__(self, emit, every=10.0):
        self.emit, self.every = emit, every
        self.line = ""  # the unfinished line as it reads now
        self.redrawn = False
        self.restart = False  # after a \r: the next text draws the line again
        self.shown = None  # the state of it copied last
        self.at = None

    def write(self, text, now):
        *done, rest = ANSI.sub("", text).split("\n")
        for part in done:
            line = self._apply(part)
            if line != self.shown:
                self.emit(line)
            self.line, self.redrawn, self.restart, self.shown = "", False, False, None
        self.line = self._apply(rest)
        if self.redrawn and self.line and self.line != self.shown and (
                self.at is None or now - self.at >= self.every):
            self.emit(self.line)
            self.shown, self.at = self.line, now

    def flush(self):
        if self.line and self.line != self.shown:
            self.emit(self.line)
        self.line, self.redrawn, self.restart, self.shown = "", False, False, None

    def _apply(self, part):
        """The line once `part` is written to it. Text after a \\r draws the
        line again, also when the \\r ended an earlier write, as
        print(..., end="\\r") leaves it."""
        line = self.line
        for i, piece in enumerate(part.split("\r")):
            if i:
                self.redrawn = self.restart = True
            if piece:
                line = piece if self.restart else line + piece
                self.restart = False
        return line


def log_line(text):
    print(redact(text), flush=True)


ECHO = {"stdout": Echo(log_line), "stderr": Echo(log_line)}


def flush_echo():
    for echo in ECHO.values():
        echo.flush()


def show(msg):
    """Copies what an IOPub message of a running cell shows to the run log."""
    kind, content = msg.get("msg_type"), msg.get("content") or {}
    if kind == "stream":
        ECHO.get(content.get("name"), ECHO["stdout"]).write(content.get("text", ""), time.monotonic())
    elif kind == "error":
        flush_echo()
        log_line(ANSI.sub("", "\n".join(content.get("traceback") or []))
                 or "%s: %s" % (content.get("ename"), content.get("evalue")))
    elif kind == "execute_result":
        text = (content.get("data") or {}).get("text/plain")
        if text:
            flush_echo()
            log_line(text if isinstance(text, str) else "".join(text))


# ------------------------------------------------------------- running it


def kernel_for(nb):
    """The notebook's kernel when the runtime has it, else python3."""
    from jupyter_client.kernelspec import KernelSpecManager

    wanted = (nb.metadata.get("kernelspec") or {}).get("name") or "python3"
    if wanted in KernelSpecManager().find_kernel_specs():
        return wanted
    print("the notebook asks for kernel %r, which this runtime does not have; using python3" % wanted, flush=True)
    return "python3"


def kill_kernel():
    """Ends the kernel's process group: it runs in a session of its own, so
    the host's SIGTERM to this worker's group does not reach it."""
    km = getattr(_client[0], "km", None)
    # jupyter_client 7 and later keep the process in the provisioner, 6 in `kernel`.
    proc = getattr(getattr(km, "provisioner", None), "process", None) or getattr(km, "kernel", None)
    pid = getattr(proc, "pid", None)
    if pid:
        try:
            os.killpg(pid, signal.SIGKILL)
        except OSError:
            pass


def on_sigterm(*_):
    kill_kernel()
    try:
        status("failed", message="stopped")
    except OSError:
        pass
    os._exit(143)


def save(nb, path):
    import nbformat

    # The copies are there to be downloaded and passed on: the token stays out
    # of them, as it does out of the run log.
    write_atomic(path, redact(nbformat.writes(nb)).encode("utf-8"))


def save_html(nb, path):
    try:
        from nbconvert import HTMLExporter

        body, _ = HTMLExporter().from_notebook_node(nb)
    except Exception as exc:  # noqa: BLE001
        print("no HTML copy of the notebook: %s: %s" % (type(exc).__name__, exc), flush=True)
        return False
    write_atomic(path, redact(body).encode("utf-8"))
    return True


def run_cells(nb, ipynb_path):
    """Runs the code cells in order; returns how many ran. Fails the run at
    the first cell that raises, after saving the notebook up to there."""
    from nbclient import NotebookClient
    from nbclient.exceptions import CellExecutionError, DeadKernelError

    class Client(NotebookClient):
        def process_message(self, msg, cell, cell_index):
            show(msg)  # first: the base raises to end the cell once the kernel is idle
            return super().process_message(msg, cell, cell_index)

    code = [i for i, c in enumerate(nb.cells) if c.cell_type == "code" and cell_source(c).strip()]
    if not code:
        fail("the notebook has no code cells")
    total = len(code)
    status("running", "run", "starting the kernel", progress=0.0)
    client = Client(nb, timeout=None, startup_timeout=180, kernel_name=kernel_for(nb),
                    resources={"metadata": {"path": WORKDIR}})
    _client[0] = client
    with client.setup_kernel():
        for n, index in enumerate(code, 1):
            first = cell_source(nb.cells[index]).strip().split("\n", 1)[0]
            status("running", "run", "cell %d of %d" % (n, total), progress=(n - 1) / total)
            log_line("--- cell %d of %d: %s" % (n, total, shorten(first, 100)))
            try:
                client.execute_cell(nb.cells[index], index)
            except CellExecutionError as exc:
                flush_echo()
                save(nb, ipynb_path)
                fail("cell %d of %d raised %s: %s" % (n, total, exc.ename, shorten(str(exc.evalue), 300)))
            except DeadKernelError:
                save(nb, ipynb_path)
                fail("the kernel stopped in cell %d of %d: it ran out of memory, or the cell ended it" % (n, total))
            flush_echo()
            save(nb, ipynb_path)
        client.set_widgets_metadata()  # what nbclient's own execute() records after the last cell
        try:
            info = client.wait_for_reply(client.kc.kernel_info())
            nb.metadata["language_info"] = info["content"]["language_info"]
        except Exception:  # noqa: BLE001
            pass
    _client[0] = None
    save(nb, ipynb_path)
    return total


# ------------------------------------------------------------- the results


class ResultsHandler(http.server.SimpleHTTPRequestHandler):
    """Lists and serves /content/outputs. A download is activity for as long as
    it runs; the host's health probe, every few seconds while a forward is
    open, is not."""

    def end_headers(self):
        # The notebook's own pages are served on a local address that later
        # forwards reuse. In a sandbox they get an origin of their own, so
        # their scripts can neither read what that address keeps in the
        # browser nor install a service worker that takes over what it serves
        # later.
        self.send_header("Content-Security-Policy", "sandbox allow-scripts allow-popups allow-downloads")
        self.send_header("X-Content-Type-Options", "nosniff")
        super().end_headers()

    def send_head(self):
        # A folder is always listed, even with an index.html in it: the
        # listing is where the results are found.
        path = self.translate_path(self.path)
        if os.path.isdir(path) and urllib.parse.urlsplit(self.path).path.endswith("/"):
            return self.list_directory(path)
        return super().send_head()

    def copyfile(self, source, outputfile):
        last = time.monotonic()
        while True:
            chunk = source.read(256 * 1024)
            if not chunk:
                return
            outputfile.write(chunk)
            # A large file takes longer than the idle stop; a stalled one counts as idle.
            if time.monotonic() - last >= 30:
                touch_heartbeat()
                last = time.monotonic()

    def do_GET(self):
        if self.path == "/health":
            body = b"ok"
            self.send_response(200)
            self.send_header("Content-Type", "text/plain")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        touch_heartbeat()
        super().do_GET()

    def do_HEAD(self):
        touch_heartbeat()
        super().do_HEAD()

    def log_message(self, *_):
        pass  # the run log is for the notebook


def results_server():
    """Binds the results port now, so a port in use fails the run before the
    notebook spends anything; requests are answered once it is done."""
    if PORT == 8080:
        fail("VM port 8080 belongs to Colab; choose another port")
    os.makedirs(OUTPUTS, exist_ok=True)
    handler = functools.partial(ResultsHandler, directory=OUTPUTS)
    try:
        return http.server.ThreadingHTTPServer(("127.0.0.1", PORT), handler)
    except OSError:
        fail("port %d is already in use on the VM; choose another port" % PORT)


# ------------------------------------------------------------- main


def main():
    os.makedirs(RUN_DIR, exist_ok=True)
    signal.signal(signal.SIGTERM, on_sigterm)
    if not NOTEBOOK:
        fail("missing notebook link")
    try:
        params = parse_parameters(PARAMETERS)
        url = notebook_url(NOTEBOOK)
    except ValueError as exc:
        fail(str(exc))
    server = results_server()
    # The notebook's kernel inherits this environment: none of the inputs, and
    # a token given for the run as HF_TOKEN. The notebook could read the token
    # from this process anyway (/proc/<pid>/environ), which is why there is no
    # way to give the worker one the notebook should not have.
    for key in [k for k in os.environ if k.startswith("PLUGIN_")]:
        del os.environ[key]
    if HF_TOKEN:
        os.environ["HF_TOKEN"] = HF_TOKEN

    busy = threading.Event()
    heartbeat_until(busy)
    status("running", "fetch", "downloading %s" % shown_url(url))
    try:
        nb = parse_notebook(download(url))
    except ValueError as exc:
        fail(str(exc))
    except OSError as exc:  # urllib's errors, timeouts included
        fail("could not download the notebook: %s" % exc)
    name = notebook_name(url, nb.metadata)
    # A name of its own, so the copy replaces none of the files the notebook writes there.
    ipynb_path = os.path.join(OUTPUTS, name[:-6] + ".executed.ipynb")
    if params:
        import nbformat

        def new_cell(source):
            return nbformat.v4.new_code_cell(source, metadata={"tags": ["injected-parameters"]})

        try:
            in_form, in_cell = set_parameters(nb.cells, params, new_cell)
        except ValueError as exc:
            fail(str(exc))
        if in_form:
            log_line("form fields set: %s" % ", ".join(in_form))
        if in_cell:
            log_line("set in a parameters cell: %s" % ", ".join(in_cell))
    os.makedirs(WORKDIR, exist_ok=True)

    started = time.monotonic()
    total = run_cells(nb, ipynb_path)
    took = duration(time.monotonic() - started)

    status("running", "results", "writing an HTML copy", progress=0.0)
    html_path = ipynb_path[:-6] + ".html"
    outputs = {"notebook": name, "cells": total, "took": took, "executed_copy": ipynb_path}
    if save_html(nb, html_path):
        outputs["html_copy"] = html_path
    busy.set()
    if params:
        outputs["parameters"] = ", ".join(params)
    # Nothing runs any more, but the runtime still bills: say so where the run ends.
    status("ready", "results", "ran %d %s in %s; the results are in %s, and the runtime keeps billing "
           "until it is stopped" % (total, "cell" if total == 1 else "cells", took, OUTPUTS),
           progress=1.0, outputs=outputs)
    server.serve_forever()


# ------------------------------------------------------------- self-test


def self_test():
    """Checks the parts that need no kernel; prints FAIL lines and returns 1
    if any check fails."""
    failures = []

    def check(name, got, want):
        if got != want:
            failures.append(name)
            print("FAIL %s: got %r, want %r" % (name, got, want))

    def raises(name, fn):
        try:
            fn()
        except ValueError:
            return
        failures.append(name)
        print("FAIL %s: no ValueError" % name)

    gh = "https://raw.githubusercontent.com/o/r/main/dir/a%20b.ipynb"
    check("github blob", notebook_url("https://github.com/o/r/blob/main/dir/a%20b.ipynb"), gh)
    check("colab github", notebook_url("https://colab.research.google.com/github/o/r/blob/main/dir/a%20b.ipynb#scrollTo=x"), gh)
    check("colab drive", notebook_url("https://colab.research.google.com/drive/1AbC-d_E?usp=sharing"),
          "https://drive.google.com/uc?export=download&id=1AbC-d_E")
    check("drive file", notebook_url("https://drive.google.com/file/d/1AbC/view?usp=sharing"),
          "https://drive.google.com/uc?export=download&id=1AbC")
    check("drive open", notebook_url("https://drive.google.com/open?id=1AbC"),
          "https://drive.google.com/uc?export=download&id=1AbC")
    check("hf blob", notebook_url("https://huggingface.co/datasets/o/r/blob/main/n.ipynb"),
          "https://huggingface.co/datasets/o/r/resolve/main/n.ipynb")
    check("hf repo named blob", notebook_url("https://huggingface.co/o/blob/blob/main/n.ipynb"),
          "https://huggingface.co/o/blob/resolve/main/n.ipynb")
    check("hf resolve kept", notebook_url("https://huggingface.co/o/blob/resolve/main/n.ipynb"),
          "https://huggingface.co/o/blob/resolve/main/n.ipynb")
    check("hf raw kept", notebook_url("https://huggingface.co/o/blob/raw/main/n.ipynb"),
          "https://huggingface.co/o/blob/raw/main/n.ipynb")
    check("hf model without owner", notebook_url("https://huggingface.co/gpt2/blob/main/n.ipynb"),
          "https://huggingface.co/gpt2/resolve/main/n.ipynb")
    check("plain", notebook_url("https://example.com/x/n.ipynb?a=1#f"), "https://example.com/x/n.ipynb?a=1")
    raises("http", lambda: notebook_url("http://example.com/n.ipynb"))
    raises("no scheme", lambda: notebook_url("github.com/o/r/blob/main/n.ipynb"))
    raises("colab page", lambda: notebook_url("https://colab.research.google.com/notebooks/intro.ipynb"))
    check("shown url", shown_url("https://u:p@x.org/a/n.ipynb?token=s3cret#f"), "https://x.org/a/n.ipynb")

    hf = urllib.request.Request("https://huggingface.co/o/r/resolve/main/n.ipynb")
    hops = Redirects("hf_x")
    moved = hops.redirect_request(hf, None, 307, "Temporary Redirect", {}, "https://huggingface.co/o/r2/resolve/main/n.ipynb")
    check("redirect keeps the token on huggingface.co", moved.unredirected_hdrs.get("Authorization"), "Bearer hf_x")
    cdn = hops.redirect_request(hf, None, 302, "Found", {}, "https://cdn-lfs.hf.co/n.ipynb")
    check("redirect drops the token elsewhere", cdn.unredirected_hdrs.get("Authorization"), None)
    raises("redirect to http", lambda: hops.redirect_request(hf, None, 302, "Found", {}, "http://huggingface.co/n.ipynb"))

    check("name from link", notebook_name("https://x.org/a/My%20Run.ipynb", {}), "My_Run.ipynb")
    check("name from colab", notebook_name("https://drive.google.com/uc?id=1", {"colab": {"name": "训练.ipynb"}}),
          "训练.ipynb")
    check("name fallback", notebook_name("https://drive.google.com/uc?id=1", {}), "notebook.ipynb")
    check("name no dots", notebook_name("https://x.org/..ipynb", {}), "notebook.ipynb")

    check("params empty", parse_parameters(""), {})
    check("params", parse_parameters('{"epochs": 3, "lr": 1e-4, "name": "a"}'), {"epochs": 3, "lr": 1e-4, "name": "a"})
    raises("params list", lambda: parse_parameters("[1]"))
    raises("params json", lambda: parse_parameters("{epochs: 3}"))
    raises("params keyword", lambda: parse_parameters('{"class": 1}'))
    raises("params name", lambda: parse_parameters('{"a-b": 1}'))
    raises("params NaN", lambda: parse_parameters('{"lr": NaN}'))
    raises("params Infinity inside", lambda: parse_parameters('{"cfg": {"a": [1, -Infinity]}}'))
    raises("params too large", lambda: parse_parameters('{"lr": 1e400}'))
    check("params large", parse_parameters('{"x": 1e308, "n": 123456789012345678901}'),
          {"x": 1e308, "n": 123456789012345678901})

    def code(src, *tags):
        return {"cell_type": "code", "source": src, "metadata": {"tags": list(tags)}}

    def new_cell(src):
        return code(src, "injected-parameters")

    cells = [code("import x"),
             {"cell_type": "markdown", "source": "epochs = 1  # @param", "metadata": {}},
             code("epochs = 1 #@param {type:\"integer\"}\n  color = \"#fff\"  # @param [\"#fff\"]\nother = 2  # @param"),
             code("lr = 0.1", "parameters"),
             code("lr = 0.5", "injected-parameters"),
             code("train(epochs, lr)")]
    got = set_parameters(cells, {"epochs": 3, "color": "#000", "lr": 0.01, "flag": True, "none": None}, new_cell)
    check("set result", got, (["color", "epochs"], ["lr", "flag", "none"]))
    check("form cell", cells[2]["source"],
          "epochs = 3  #@param {type:\"integer\"}\n  color = '#000'  # @param [\"#fff\"]\nother = 2  # @param")
    check("markdown untouched", cells[1]["source"], "epochs = 1  # @param")
    check("old injected cell dropped", [c["source"] for c in cells].count("lr = 0.5"), 0)
    check("injected after parameters", cells[4]["source"], "# Parameters\nlr = 0.01\nflag = True\nnone = None")
    check("injected tags", cells[4]["metadata"]["tags"], ["injected-parameters"])
    top = [code("print(1)")]
    set_parameters(top, {"n": [1, "a"]}, new_cell)
    check("injected at top", [c["source"] for c in top], ["# Parameters\nn = [1, 'a']", "print(1)"])
    stale = [code("epochs = 1  # @param", "parameters"), code("epochs = 5", "injected-parameters"),
             code("train(epochs)")]
    check("form only result", set_parameters(stale, {"epochs": 3}, new_cell), (["epochs"], []))
    check("form only drops the old injected cell", [c["source"] for c in stale],
          ["epochs = 3  # @param", "train(epochs)"])
    multi = [code("values = [  # @param {type:\"raw\"}\n    1,\n]")]
    raises("form value past its line", lambda: set_parameters(multi, {"values": [3]}, new_cell))

    lines = []
    echo = Echo(lines.append, every=10)
    echo.write("plain\nhalf", 0)
    echo.write(" line\n\x1b[31mred\x1b[0m\n", 1)
    for i, now in ((10, 2), (20, 3), (50, 13), (90, 14)):
        echo.write("\r%d%%|##" % i, now)
    echo.write("\r100%|##\n", 15)
    echo.write("tail", 16)
    echo.flush()
    check("echo", lines, ["plain", "half line", "red", "10%|##", "50%|##", "100%|##", "tail"])
    lines = []
    echo = Echo(lines.append, every=10)
    for now, text in enumerate(("10%\r", "20%\r", "done\n", "50%\r", "\n", "90%\r")):
        echo.write(text, now)
    echo.flush()
    check("echo after a write that ends in \\r", lines, ["10%", "done", "50%", "90%"])

    check("duration s", duration(59), "59s")
    check("duration m", duration(61), "1m 01s")
    check("duration h", duration(3720), "1h 02m")

    SECRETS.append("hf_secret")
    check("shorten hides a secret it would cut", shorten("raised for hf_secret", 16), "raised for ***")
    SECRETS.pop()
    print("%d checks failed" % len(failures) if failures else "OK")
    return 1 if failures else 0


if __name__ == "__main__":
    if len(sys.argv) == 2 and sys.argv[1] == "--self-test":
        sys.exit(self_test())
    try:
        main()
    except SystemExit:
        raise
    except Exception as exc:  # noqa: BLE001
        fail("worker error: %s: %s" % (type(exc).__name__, exc))
