# Roadmap

Colab Playground's core is deliberately small: **Colab accounts, starting and stopping runtimes,
and switching between them**, with the cost guards and port forwarding that make that safe and
useful. Everything else is a plugin. This file records what is planned but not built, so the
ideas and the reasoning are not lost.

## Recorded for later

### Keeping data that must survive the runtime

A stopped runtime is wiped, and the guards stop runtimes on their own. A session could carry a
**keep plan**: VM paths plus one or more targets. Plugins would declare the paths that matter
(`[[keep]] path = "/content/outputs"`); the user picks the targets.

| Target | Runs where | Survives an app-closed stop | Notes |
| --- | --- | --- | --- |
| Local folder | App pulls (tar on the VM, `colab download`) | No | Small/medium files. |
| Hugging Face repo | VM pushes (`hf upload`) | Yes | Fastest for checkpoints and trained models. |
| Google Drive | VM copies into the mount | Yes | Needs browser consent per VM. |

- Triggers: manual "Save now"; before every app-initiated stop; optionally every N minutes; and
  VM-side during the watchdog's wind-down.
- Drive: the app connects it for a plugin that asks for it, when the user chooses to
  ([PLUGINS.md](PLUGINS.md#google-drive)). The keep plan adds copying the paths into it, and
  pushing what is written there to Drive before an app-initiated stop. A runtime that has no Drive
  yet gets it when the user picks Drive as a target, in the New session dialog or later while it
  runs, since Colab mounts Drive at any time on a connected runtime. Before building on the
  connection, see it work with the Google Drive check of the
  [real-mode checklist](TESTING.md#real-mode-checklist).
- Tokens: the CLI already passes values to the VM with `colab exec --env KEY=VALUE` (in memory,
  not on disk); that is how a Hugging Face token reaches a plugin. Colab's notebook "Secrets"
  (`google.colab.userdata`) are not exposed by the CLI.
- v1 ships only the hook points: the watchdog's wind-down phase, `[[keep]]` and `needs` in the
  plugin manifest, secret slots in the keyring vault, and `StopOptions` on the stop path, where a
  pre-stop step will be added.

### Headless control

`colab-playground ctl` reads what the running app shows and makes changes through it, and
`colab-playground mcp` offers the same commands to agents ([COMMAND_LINE.md](COMMAND_LINE.md)).
The next steps keep the same footing: `ctl` asks the copy of the app that owns the state, nothing
works until the user allows control from the command line, and nothing changes until they also
allow changes.

- **More commands that change things:** run a plugin, on the footing the others have: a preview
  unless `--yes` is given, and an operation id for one that waits on a backend call. A secret
  reaches a command on standard input, never as an argument.
- **What stays in the window:** signing in, removing an account, cancelling an auto-stop (it
  loosens a cost guard), changing the defaults (the limits an agent works within), installing or
  removing a plugin, and updating the app.
- **Starting without a window:** the app as an owner in the background, for a computer nobody
  looks at. The app already keeps running behind its tray icon once its window is closed
  ([USAGE.md](USAGE.md#closing-the-window)), but it always starts with one, and it needs a desktop
  to show the icon.
- **Transferring files** to and from a runtime, beside running code there (`exec`). `colab
  upload` and `colab download` put the runtime's proxy token in the text of an HTTP error, so
  their errors must be cleaned before they reach an answer or a log. Before building it, look at
  Google's [colab-mcp](https://github.com/googlecolab/colab-mcp), an MCP server that bridges a
  local agent to a Colab session open in the browser: compare its tool names and how it runs code
  with `exec` and `run_code`, and say in
  [COMMAND_LINE.md](COMMAND_LINE.md#control-from-an-mcp-client) how the two differ.

### Plugins worth writing

- Model training / fine-tuning that pushes checkpoints to a Hugging Face repo.
- Image-generation UIs, dataset preparation.
- Other storage targets (S3, GCS) for the keep plan.

### The Colab API as a backend

Colab has an official REST API and a hosted MCP endpoint
([announcement](https://medium.com/google-colab/the-google-colab-api-and-mcp-endpoint-for-developers-and-agents-65cfef497056)).
A backend built on the API would send HTTPS requests itself instead of starting `colab`: a third
implementation of the `Backend` trait beside the CLI one and the mock.

- **What the API offers** (from the announcement): create, get, list and delete runtimes; list the
  machine types the subscription allows and read the subscription tier; each runtime returns the
  credentials of its Jupyter server; OAuth 2.0.
- **What it would improve:** no WSL on Windows and no CLI to install. The app would keep one token
  per account, so switching accounts would no longer change the `colab` sign-in of the whole
  machine. Hardware an account is not entitled to would be known before a start, not after a
  failed one.
- **To find out first:** the announcement mentions neither the compute-unit balance and burn rate
  (what the cost guards read) nor SSH (what port forwarding uses). Running code would mean
  speaking the Jupyter protocol to the runtime; `execute_code` exists only on the MCP endpoint.
- **Sign-in cost:** the API must be enabled in a Google Cloud project that has an OAuth client.
  Either every user creates their own, or the app ships a client that Google has verified.

### Platform and distribution

- **Optional installers** next to the portable files, for people who prefer one: an MSI or MSIX for
  Windows, a DMG for macOS, a `.deb`, an AppImage or a Flatpak for Linux. The portable files stay
  ([RELEASING.md](RELEASING.md#the-downloads)). Each format needs its own step in `package.yml`
  (for example WiX for an MSI, `hdiutil` for a DMG) and a decision on what uninstalling does with
  the settings and data. An installer would also be the place to put a `colab-playground` command
  on `PATH` for [`ctl`](COMMAND_LINE.md), and on Linux to install the launcher entry and icon
  that the archive's `share` holds, which are now copied by hand
  ([USAGE.md](USAGE.md#add-it-to-the-applications-menu-on-linux)).
- **Code signing and notarisation** are deliberately not planned for now, so Windows SmartScreen and
  macOS Gatekeeper ask users to confirm the first launch ([USAGE.md](USAGE.md#install-a-release)).
  Windows would need an Authenticode certificate or a signing service and a `signtool` step; macOS
  needs a paid Apple Developer ID, signing with the hardened runtime, notarisation with `notarytool`
  and stapling. The keys would live in Actions secrets.
- Downloads for more targets: Windows and Linux on Arm64, macOS on Intel.
- A plugin index (discover and update plugins from inside the app).
- Native-Windows CLI support (without WSL), ADC / gcloud authentication.
- Operating sessions on a non-active account without switching (a per-operation account lock,
  as `colab-account-changer`'s pool does).
