# Colab notes: hard-won gotchas

Lessons from deploying GGUF models on Colab GPUs with the `colab` CLI (first
deployment 2026-11-16, google-colab-cli 0.8.0), plus behaviour read from the CLI
source (github.com/googlecolab/google-colab-cli). Colab Playground's core and the
bundled `llama-cpp` plugin are built around every item here; keep them in mind
when changing either.

## Billing

- A runtime bills for as long as it **exists**, whether or not anything runs on
  it. Closing a tunnel or the app does not stop billing; only stopping the
  session (or the VM-side watchdog releasing it, or Colab ending it) does.
- The rate follows the machine Colab assigns, not only what was asked for: an
  A100's 40 GB card bills less than its 80 GB card, and the high-RAM shape
  bills differently from the standard one (reported 2026-12-05). Colab
  reports only the account's total rate.
- Colab publishes no rate table and changes rates without notice: the A100
  and G4 rose sharply around the start of December 2026
  (github.com/googlecolab/colabtools/issues/6379).
- Rough timings for a 29 GB model on an A100: allocation ~1 min, download
  ~2 min, load + warm-up ~2 min.

## When Colab ends a runtime

- Colab ends a runtime it sees no use of, with everything on it. The CLI sends
  no keep-alive: by 2026-09-25 Colab's backend no longer heeded the client's
  ping (`GET /tun/m/<endpoint>/keep-alive/`); it keeps a runtime alive "based
  on kernel activities and active connections" (google-colab-cli #144, which
  removed the ping so that others would not copy it). Before that change, CLI
  sessions whose ping failed were ended within minutes (google-colab-cli #14).
- A `colab ssh` connection counts. Asked about a job left under ssh and tmux,
  a Colab contributor answered that Colab mostly looks for live connections to
  the VM, and that once the SSH connection closes the VM "will likely be shut
  down soon after" (google-colab-cli #160, 2026-10-01).
- How long Colab waits is not published. Its FAQ says runtimes "time out if you
  are idle" and that the limits are not published; for Pro+ it says idle
  timeouts "only apply if code execution terminates". Whether a process started
  outside a cell (`start_new_session=True`) counts as code execution is not
  known, nor whether activity from inside the VM counts.

## Hardware

- Colab picks the concrete machine. An **A100 is randomly 40 GB or 80 GB** and
  cannot be requested; `--high-mem` only changes system RAM. Hence the
  provisioning loop: allocate, probe `nvidia-smi`, keep or stop and retry.
- L4, G4, H100 and the TPUs come in one machine shape. Colab ignores
  `--high-mem` for L4 and the TPUs, but a G4 or H100 request that has it
  fails (seen 2026-12-05).
- `colab new` rejects accelerators the account is not entitled to with
  **HTTP 400** ("Backend rejected accelerator"): retrying cannot help. **HTTP
  412** ("Allocation refused") means too many sessions or a temporary capacity
  limit: retrying later may help.
- `colab new` can also get **no answer at all**. Each `POST /assign` waits 120 s
  (google-auth's default read timeout), then the CLI retries 3 times with a
  10/20/40 s backoff, re-checking the assignment by its notebook hash in
  between. After about 9.5 minutes it exits 1 with a `ReadTimeout` traceback
  (later releases print `[colab] Allocation request for … timed out.`).
  Seen on 2026-11-18 for an A100 on an account its owner reports has no
  subscription, whose `ccu-info` listed A100 as eligible; an L4 had worked
  30 s earlier. The `COLAB_CLI_ASSIGN_RETRIES`, `COLAB_CLI_RETRY_BACKOFF` and
  `COLAB_CLI_REQUEST_TIMEOUT` environment variables tune that loop;
  `COLAB_CLI_ASSIGN_RETRIES=0` makes `colab new` send its request once.
- When Colab has **no free machine** with the accelerator, `POST /tun/m/assign`
  answers **HTTP 503** about 30 s after the request, with Google's generic
  error page and no `Retry-After`. The CLI asks again in the same loop, says so
  only in its log, and then exits 1 with a traceback ending in
  `ColabRequestError: … /tun/m/assign?…: Service Unavailable` (0.8.0, wrapped
  inside the URL); later releases print `[colab] Backend returned HTTP 503
  while allocating …` instead (google-colab-cli #308).
- It is per accelerator and can last. On 2026-11-16 an A100 got a machine on
  its fourth request, and an L4 six seconds after an A100 had got four 503s;
  on 2026-12-05 every GPU request of one account from 05:10 to 06:21 got 503
  (43 for a G4, 7 for an H100, 4 for an A100). No assignment ever turned up
  after a 503: neither the CLI's re-check by notebook nor a later listing found
  one. Neither the CLI nor Colab's API exposes a queue, a position or a time.
  Users report that the web UI waits a few minutes, then offers another
  accelerator (colabtools #6281, #6299); Colab's VS Code extension moves to
  another accelerator by itself. An account that has not yet accepted Colab's
  terms in a browser gets the same 503 for every accelerator
  (google-colab-cli #308).
- In 0.8.0 an unknown `--gpu` value is rejected; older releases silently fell
  back to A100. Validate locally either way.

## Where a runtime runs

- Colab picks the region. `colab new` (0.8.0) sends only the accelerator,
  variant and shape, the Colab API's `runtimes.create` takes no location
  either, and neither the CLI's assignment models nor the API's `Runtime`
  report one.
- The host of the runtime's proxy URL names it:
  `8080-m-s-…-b.us-west1.prod.r.colab.dev`. The CLI keeps that URL in its
  state file, and every assignment it lists carries the same host. Seen on two
  CPU runtimes (2026-11-27, `us-west1` and `us-central1`); whether GPU and TPU
  hosts look the same is not known.
- On the first, the metadata server answered `instance/zone` with 404, no
  environment variable named a region, and two IP geolocation services
  (Cloudflare's `cdn-cgi/trace`, ipinfo.io) placed its address in The Dalles,
  Oregon, where `us-west1` is.

## The runtime's Jupyter server

- The CLI reaches it at the runtime's proxy URL with the query parameters
  `authuser=0` and `colab-runtime-proxy-token` (its `ContentsClient`). The URL
  and the token are in the state file and in every listed assignment.
- `/api/status`'s `started` and the VM's `/proc/uptime` say when the VM came
  up, not when Colab assigned it. On a CPU runtime (2026-12-01) both were about
  15 minutes before `colab new` began: Colab starts VMs ahead. Nothing on the
  server tells how long a runtime opened in the browser has billed.
- On the same runtime, `/api/status` never moved `last_activity`.
  `GET /api/sessions` moved it, and did not with `no_track_activity=1`; four
  `GET /api/contents/...` reads, three without that parameter, did not. Until
  the first `/api/sessions` it held a time from before the assignment; from
  16 s after that call it moved about every 45 s with no client connected, for
  reasons not known. Right after `colab new`, `/api/sessions` returned none.

## The CLI's state (`--config`)

- `colab sessions` (and any command that resolves a session) **prunes local
  records whose endpoint is not assigned to the account currently signed in**.
  With several accounts sharing one state file, listing under account B
  deletes A's records. Every account therefore gets its own state file, passed
  with `--config` on every call, including inside the ssh `ProxyCommand`.
- `colab new -s NAME` with a name that already exists silently overwrites the
  local record; the previous VM becomes an unnamed `[?]` orphan. Never reuse a
  name that is still listed.
- `colab new` writes the record, and a `session_created` line with the
  `endpoint` to `~/.config/colab-cli/history/<name>.jsonl`, only once the
  runtime is ready: on a CPU runtime (2026-12-01), 5 s after `new` began, as it
  returned. The record holds no time, so that line is the only one on the host
  of when the CLI got a runtime.
- `[?]` in `colab sessions` is an assignment without a local record (opened in
  the browser, created under another state file, or a failed `new`). It still
  bills. `colab stop` cannot address it by name; it can be released through
  the CLI's API client (`Client.unassign(endpoint)`), or with a throw-away state
  file holding a placeholder record for that endpoint.
- `colab stop` of an unknown name printed "not found" on **stdout** and exited
  **0** in 0.8.0; since 0.8.1 it prints "not found" on **stderr** and exits
  **1**. Confirm a stop by listing again.
- `IDLE` and `BUSY` in `colab status` are the CLI's own bookkeeping, not the
  kernel's state: `exec`, `repl`, `run`, `auth`, `drivemount` and `install`
  set `running` in the session's record while they run code and clear it
  afterwards. It is one field that each writes without regard to the others,
  and a killed one does not clear it, so neither `IDLE` nor `BUSY` says for
  certain whether one of them runs. No other command sets it and nothing is
  read from the runtime: a process started detached and a connected
  `colab ssh` do not show in it, and a `[?]` is not listed at all. Colab does
  not see it either: it tells nothing about
  [when Colab ends a runtime](#when-colab-ends-a-runtime).
- The CLI keeps exactly **one** OAuth token, in the OS keyring
  (`google-colab-cli` / `oauth_token`; SecretService over D-Bus in WSL);
  `colab logout` was added in 0.8.1 (0.8.0 had none). A missing token makes
  *any* command start the copy-paste OAuth flow: URL on stderr, then `input()`
  on stdin. For `colab exec` that stdin is the code being executed. Watch
  stderr for "To authorize colab-cli" and kill the process. A locked keyring
  prints "Could not read the OAuth token from the OS keyring".
- A legacy `~/.config/colab-cli/token.json` is migrated into the keyring when
  the keyring slot is empty, which matters while adding an account.
- Most subcommands run a daily update check; `version`, `help`, `whoami`,
  `url`, `log` and piped `ssh` do not.
- Every command appends its HTTP requests and answers (status, headers, body,
  with tokens redacted) to `~/.config/colab-cli/colab.log`. It is the only
  place that shows the answers a command retried.

## `colab exec`

- It runs **Python** in the runtime's Jupyter kernel (use `subprocess` for shell
  commands). `--timeout` is an *idle* limit (seconds without output; default
  30, 0 = none).
- In 0.8.0 it exited **0 even when the code raised**; since 0.8.1 a remote
  Python exception exits non-zero (1, or `N` for `SystemExit(N)`), with the
  traceback on stderr. Snippets therefore still print one marker line
  (`__CPG_RESULT__ {json}`) on success. CLI-level failures also exit non-zero:
  "appears to be lost (404/401)", "Session '…' not found.", "Connection was
  lost.", "Timeout waiting for …".
- `--env K=V` is implemented by prepending `os.environ[K] = V` to the code, so:
  - values **persist in the kernel process** afterwards;
  - the CLI records every executed cell locally, prelude included, in
    `~/.config/colab-cli/history/<session>.jsonl`. That path is fixed and does
    not follow `--config`.

  Colab Playground passes secrets this way: they travel in memory to the VM.
  Immediately after such a call it redacts them from that history file (best
  effort) and removes them from the kernel's environment. The app itself never
  writes them anywhere. See the security notes in `docs/PLUGINS.md`.
- Long or flaky work must not run *inside* `exec`. Running a server with
  `%%bash` through `exec` ended in "RuntimeError: Connection was lost." with
  nothing started. Start work with `subprocess.Popen(..., start_new_session=True)`;
  the `exec` call returns in seconds and the host polls with short `exec` calls.
- Every `exec` on a runtime goes to the same kernel, which runs one cell at a
  time: a cell that waits holds up every later `exec` there. A call that reaches
  its `--timeout` exits 1 ("Timeout waiting for output") but leaves its cell
  running, since the CLI does not interrupt the kernel. Plugin runs and
  `ctl exec` both start their work as a process of its own for these reasons.

## `colab ssh`

- **Minimum CLI version 0.8.1:** since 2026-12-02, Colab runtimes reject
  `/colab/ssh` WebSocket upgrades carrying an `Origin` header with **HTTP 403**.
  CLI 0.8.0 sends `Origin` by default and fails on every fresh runtime; 0.8.1
  passes `suppress_origin=True` (upstream #325). The app warns when the
  installed CLI is below `0.8.1` and offers an in-app upgrade (`--upgrade`).
- A runtime allows **one** concurrent `colab ssh` connection; a second gets
  **HTTP 429** ("Already-active SSH session"). Background status polling over
  ssh once blocked the tunnel (and vice versa). The tunnel owns the ssh slot;
  everything else uses `colab exec`.
- **Cost trap:** `colab ssh --proxy-mode -s NAME` *creates* a runtime when
  `NAME` is not in its state file, and so does a bare `colab ssh` (no `-s`)
  when the state file holds no session; both go through `colab new`. A tunnel
  reconnecting after its session was stopped would silently start a new billed
  VM. Checking the record before starting the CLI is not enough: the CLI reads
  the state file only once it has started, `colab stop` drops the record last
  (after shutting the kernel down and releasing the runtime), and `colab
  sessions` prunes the record of a runtime that ended on its own. Every
  allocation in the CLI goes through `Client.assign`, so the app's tunnels run
  the CLI's entry point with that method replaced by a refusal, and run no CLI
  that lacks it. A stop in the app also closes the session's tunnels first and
  refuses new ones until it is done.
- The server accepts ed25519/ecdsa keys only (RSA is rejected). The CLI sends
  the first of `~/.ssh/id_ed25519.pub`, `id_ecdsa.pub`.
- The tunnel lives with the process that started it; the VM keeps running when
  it ends.

## `colab drivemount`

Read from the CLI's source and Colab's `google.colab.drive`; not yet seen on a
runtime.

- It runs `drive.mount('<path>')`, with the path written into that Python as
  given (default `/content/drive`), in a kernel it starts for the call: unlike
  `colab exec`, it gives `ColabRuntime` no `kernel_id` from the session's record,
  and disconnecting leaves that kernel running, one more with every call.
- `drive.mount` asks the frontend for the consent (a `colab_request` of type
  `dfs_ephemeral`) even when Drive is mounted already, and waits for the answer
  for its `timeout_ms`: **120 s**, which the CLI leaves as is. Without an answer
  it carries on and starts DriveFS anyway, without the consent; code sent to that
  kernel meanwhile waits behind it. An answer with an `error` ends `drive.mount`
  at once with a `MessageError`. Once answered, it goes on in the kernel whatever
  becomes of the CLI.
- The CLI first checks whether the consent is there (a dry run). If not, it
  prints the consent URL, tries to open a browser and waits for Enter on
  `/dev/tty`, else on stdin, ignoring what it reads (end of input counts as
  Enter). Then it hands the consent over: in 0.8.0 it answered the kernel only
  if that request returned HTTP 200, and otherwise printed "Error propagating"
  and left the kernel waiting; since 0.8.1 it reports the failure via
  `_report_propagation_failure` and still sends an empty `colab_reply` (without
  `error`), which `drive.mount` treats as an answered consent unless intercepted.
- The whole call is limited to 600 s, and it exits **0** even when the mount
  failed (the traceback goes to stderr). Success prints "Mounted at
  /content/drive".
- DriveFS mounts on the mount point itself (`fuse.drive` in the mount table); the
  user's files are in `MyDrive` under it (Colab's check for an existing mount
  looks for `My Drive`). The mount point must be empty or missing.
- Writes reach Drive in the background. `drive.flush_and_unmount()` pushes them
  and unmounts, with no messages to the frontend.
- Killed mid-call, the CLI leaves `running` set in its state file, which only
  `colab status` shows ("BUSY").

## llama.cpp on the VM

1. **Do not build from source.** `cmake -DGGML_CUDA=ON` takes 10+ minutes on a
   12-core VM while the A100 bills. The releases ship
   `llama-<tag>-bin-ubuntu-cuda-12.8-x64.tar.gz` plus
   `cudart-llama-<tag>-bin-ubuntu-cuda-12.8-x64.tar.gz`; copy the cudart
   libraries next to `llama-server`. The CUDA 12.8 build works on Colab's 580
   driver (CUDA 13). (If you ever must build: `nvcc` lives in
   `/usr/local/cuda/bin`, not on the ssh `PATH`.)
2. **Silent CPU fallback.** The prebuilt binary needs `libcuda.so.1`, which
   Colab keeps in `/usr/lib64-nvidia`, outside the library path of ssh and
   background processes. llama.cpp then falls back to CPU without an error
   (`--list-devices` shows `(none)`, GPU memory stays at 0). Set
   `LD_LIBRARY_PATH=<bindir>:/usr/lib64-nvidia`, require `CUDA0` in
   `--list-devices` before starting, and check GPU memory use afterwards.
3. **Port 8080 is Colab's** (a node process listens on `*:8080`). Use 8000.
4. **The first request is slow** (CUDA kernel JIT; ~1 tok/s prompt processing
   once, then ~85 tok/s). Send a warm-up request before reporting ready.
5. **GitHub "latest" has no assets** (it points at a `v1.0.0` without
   binaries). List the newest `bNNNN` tags with `git ls-remote --tags` and try a
   few (the newest may still be uploading); fall back to a verified tag
   (`b12430`). Avoid the GitHub API: Colab's shared egress IPs hit anonymous
   rate limits.
6. `hf download` needs a recent `huggingface_hub[hf_xet]` (the upgrade warns
   about Colab's preinstalled `datasets`; harmless). A 29 GB Q8_0 downloads in
   about 2 minutes.
7. Start with `-ngl 999 -fa on --jinja -np 1`. When startup fails (usually out
   of memory), fall back KV cache `f16 → q8_0`, then MTP on → off.

## Estimating GPU memory (ScarletKc-2.0 Q8_0 example)

ScarletKc-2.0 (Qwen3.5 architecture) has 64 layers, of which only 16 use full
attention (the rest are linear attention), so its KV cache is small: per token
16 layers × 2 (K, V) × 4 heads × 256 dims × 2 bytes = 64 KiB.

| Item | 256k ctx, f16 KV | 256k ctx, q8_0 KV |
|---|---|---|
| Q8_0 weights | 27.1 GiB | 27.1 GiB |
| mmproj + compute buffers | ~2 GiB | ~2 GiB |
| KV cache | ~16 GiB | ~8.5 GiB |
| MTP draft KV | ~1 GiB | ~0.5 GiB |
| Total | ~46 GiB: fits 80 GB, not 40 GB | ~38 GiB: tight on 40 GB |

Measured on an A100 80 GB (256k, f16 KV, MTP on): 46.8 GiB used, ~64 tok/s
generation, ~50 % MTP acceptance. The plugin's `quant = auto` uses the same
arithmetic (weights + mmproj + KV per token from the GGUF header × context +
1.5 GiB + 5 % of the weights, against 97 % of GPU memory): Q8_0 on 80 GB, Q6_K
with a q8_0 KV cache on 40 GB.

## Releasing a runtime from inside the VM

`google.colab.runtime.unassign()` is a `POST http://$TBE_RUNTIME_ADDR/unassign`.
The variable is in the kernel's environment; a process started from the kernel
inherits it (the watchdog also records it at launch). This lets a detached
watchdog end billing even if the app is gone.

## Host-side quirks

- In Windows Git Bash, `curl -d '{"content":"中文"}'` sends the local code
  page, not UTF-8. Put JSON in a UTF-8 file and use `--data-binary @file`.
- Under WSL2, a listener on `127.0.0.1` inside WSL is reachable from Windows
  `localhost` (localhost forwarding), which is what tunnels rely on.
