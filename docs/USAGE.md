# Using Colab Playground

How to install the app and keep it up to date, build it and choose its backend, try it with demo
data, and find what it stores. What the app does is in the [README](../README.md); the principles
and rules behind it are in [DESIGN.md](DESIGN.md).

## Install a release

Download the file for your computer from the
[latest release](https://github.com/scarletkc/colab-playground/releases/latest); there is no
installer. Later versions install from inside the app (see [Updates](#updates)); settings and data
stay where they are (see [Where things are stored](#where-things-are-stored)).

- **Windows x64:** `colab-playground-x86_64-pc-windows-msvc.exe` is the whole app; run it. It is
  not code-signed, so SmartScreen may say "Windows protected your PC": click **More info**, then
  **Run anyway**.
- **Linux x64:** unpack `colab-playground-x86_64-unknown-linux-gnu.tar.gz` (`tar -xzf <file>`) and
  run `colab-playground` in the folder it creates, or
  [add it to the applications menu](#add-it-to-the-applications-menu-on-linux). It needs glibc
  2.35 or newer (for example Ubuntu 22.04 or Debian 12 and later) and libraries a desktop
  installation already has: libxcb, libxkbcommon and libxkbcommon-x11.
- **macOS 11 or later on Apple silicon:** unzip `colab-playground-aarch64-apple-darwin.zip` and
  move `Colab Playground.app` to Applications (opened where it was unzipped, it cannot update
  itself). It is not notarised by Apple, so macOS refuses the first launch: try to open it once,
  then open System Settings → Privacy & Security and, under Security, click **Open Anyway**
  (offered for about an hour after the attempt) and enter your login password. After that it opens
  normally.
- `SHA256SUMS` in the same release lists the SHA-256 of each file; compare it with the output of
  `sha256sum <file>` (Linux), `shasum -a 256 <file>` (macOS) or `Get-FileHash <file>` (PowerShell).
  `SHA256SUMS.sig` is the project's signature of that list, which the app checks before it
  installs an update ([what it covers](RELEASING.md#the-update-signature)).

A download is a release build without demo data: it always uses the real Colab CLI (see
[Build and run](#build-and-run)), so the real-mode requirements below apply.

### Add it to the applications menu on Linux

The folder's `share` holds a launcher entry and the icon in several sizes, laid out as in
`~/.local/share`. Copied there, they put Colab Playground in the applications menu, and give its
window the app's icon in the dock, taskbar and window switcher instead of a generic one. Put the
folder where it is going to stay, then run, in the folder:

```sh
data="${XDG_DATA_HOME:-$HOME/.local/share}"
mkdir -p "$data" && cp -R share/. "$data/"
sed -i "s|^Exec=.*|Exec=\"$PWD/colab-playground\"|" "$data/applications/colab-playground.desktop"
```

- The entry starts the program by its full path. Updates keep it working, because they put the
  new version at the same path. After moving the folder, run the commands again in its new place.
- If the folder's path contains `"`, `` ` ``, `$`, `\`, `%`, `&` or `|`, move the folder first:
  the commands do not escape these characters.
- A folder downloaded before the launcher entry was added has no `share`, even once it has
  updated itself: an update replaces the program and the documents beside it, and adds nothing.
  Take `share` from the latest release's archive, in the folder:
  `tar -xzf <file> --strip-components=1 colab-playground-x86_64-unknown-linux-gnu/share`.
- To remove the entry and the icons, with `data` set as above:
  `rm "$data/applications/colab-playground.desktop" "$data"/icons/hicolor/*/apps/colab-playground.png`.

## Updates

The app checks GitHub for a newer release, and installs it when you ask.

- **Automatic check:** shortly after each start, then once a day while the app runs. A check that
  fails is tried again every hour until one gets an answer. Turn it off in Settings → About →
  "Check for updates automatically".
- **By hand:** Settings → About → "Check for updates".
- **When a newer version exists:** a notice appears once for that version, and the Settings entry
  stays marked until you have updated. "Download and restart", on the notice and in Settings →
  About, first says what a restart affects: open port forwards close, runtimes keep running and
  billing, and an auto-stop set on a runtime keeps working. It then downloads the version, checks
  it, puts it in place of the running one and restarts; the steps are shown as they happen, and
  Cancel works until the new version is being put in place. It waits while a runtime is being
  started, a deployment runs, an account is being added or the CLI is being installed. "What's
  new" opens the release page.
- **The check before installing:** the download must match `SHA256SUMS` in the release, and
  `SHA256SUMS` must carry the project's signature for that release (see
  [The update signature](RELEASING.md#the-update-signature)). If anything fails, this version stays
  as it is and keeps working (in the rare case that it cannot be put back where it was, the app
  says where it is now). A download that fails the check is not installed, and the app does not
  offer that version's download page either.
- **When the app cannot update itself** it says why and offers "Open download page" instead, where
  you download the new version as in [Install a release](#install-a-release) and replace the old
  file or app. That happens when the app cannot write to its folder (for example
  `C:\Program Files`), when macOS runs it from where it was unzipped (move it to Applications), for
  a build that is not a release download (such as `cargo run`), and when its files are not laid out
  as the download leaves them.
- **What is sent:** the check is one request for this repository's latest release. Installing
  downloads `SHA256SUMS`, `SHA256SUMS.sig` and the file for your computer from that release. Each
  request carries the app's version and nothing about you or your computer.
- On Windows the replaced program is deleted the next time the app starts.
- A check that fails is reported in Settings → About (and in a message when you started it by hand).
- Demo data never contacts GitHub: it simulates the download, the check and the installation, and
  replaces nothing.

## Feedback

- **Any time:** Settings → About → "Give feedback" opens GitHub in your browser, where you choose
  to report a problem or suggest an idea. Either form has the app's version and operating system
  filled in.
- **When the app asks:** after a few runtimes or deployments, the app asks whether you enjoy it,
  with "Star on GitHub" (the project page) and "Give feedback". It asks only right after you stop
  a runtime while nothing else runs or starts, at most twice, and never again once you choose
  either link.
- **What is sent:** opening the issue forms passes the app's version and operating system to
  GitHub in the link. Nothing is posted until you submit the form, and the app itself sends nothing.
- **Sponsoring:** Settings → About → "Sponsor on GitHub" opens the author's GitHub Sponsors page
  in your browser. The app never asks for it.

## Requirements

- Rust: the version in `rust-version` under `[workspace.package]` in
  [`Cargo.toml`](../Cargo.toml), or newer.
- Linux build: `libxkbcommon-x11-dev` and `libfontconfig-dev` (Ubuntu package names). Windows and
  macOS need nothing beyond the Rust toolchain.
- Real mode only: on Windows, WSL with a Linux distribution; inside it (or locally on macOS and
  Linux) `bash`, `ssh` for port forwarding, a keyring the CLI can use, and either the Colab CLI
  (`colab`, package `google-colab-cli`) or `uv` / `python3` to install it. Installing plugins from
  a Git URL uses the `git` of the computer running the app (Git for Windows on Windows).

## Build and run

```sh
cargo run -p colab-playground              # debug build: demo data (mock backend)
cargo run -p colab-playground -- --real    # debug build against the real Colab CLI
cargo run -p colab-playground --release    # release build: real Colab CLI by default
```

- Debug builds default to the **mock** backend, release builds to the **real** one.
- `--mock` or `--real` overrides the default; without a flag, `COLAB_PLAYGROUND_BACKEND=mock` or
  `=real` does. A flag wins over the variable. Both flags at once, or any other value of the
  variable, is an error (exit code 2).
- An unknown argument, a flag without its value, or a demo flag without `--mock` is an error too
  (exit code 2, with the usage line on standard error), so a mistyped flag never starts the other
  backend. Mock mode shows a **Demo data** badge, and Settings → About → Backend names the backend
  in use.
- The mock backend is the `mock` cargo feature, on by default. Release downloads are built without
  it (`--no-default-features`), so they run only the real backend: there `--mock`, the demo flags
  and `COLAB_PLAYGROUND_BACKEND=mock` are errors (exit code 2), and Settings → About has no
  Backend row. A debug build without it starts only with `--real`.
- One copy runs per backend: starting the app again while it runs brings its window to the front
  instead. A demo copy and a real one can run side by side, and so can demo copies with different
  `COLAB_PLAYGROUND_CONFIG_DIR` folders.

## Demo data

The mock backend is a deterministic simulation: it never runs WSL or the CLI, never touches a
Google account, and bills nothing. Its sign-in opens a placeholder Google URL; any code is accepted.

```sh
cargo run -p colab-playground -- --mock-scenario signed-out --mock-fail cli-missing
```

- `--mock-scenario demo` (default): two accounts; on the active one an A100 session, a T4 session
  and a runtime "opened in the browser"; one runtime on the second account.
  `single`: one account, nothing running. `left-running`: one account and a deployment the app
  started before it was last closed, which it picks up again. `outside`: one account with a
  runtime started with the Colab CLI and one opened in the browser. `signed-out`: first run, no
  account.
- `--mock-fail a,b,…` injects failures: `cli-missing`, `install-fails`, `install-off-path` (the
  install succeeds but `colab` is still not found, as when it lands in a folder outside `PATH`;
  add `cli-missing`), `keyring`, `usage-fails`,
  `login-invalid-code`, `login-unverified`, `not-entitled` (A100 and H100), `no-answer` (Colab
  never answers a request for an A100: after a minute the progress says how long it has waited,
  after two minutes the attempt fails and the next one starts, and cancelling it shows the cleanup
  of the runtime the request got anyway), `no-capacity` (Colab has no free A100 or G4 for the
  first three requests, answering each after 30 s, so the start waits about two and a half
  minutes), `ssh-busy` (the first
  forward gets HTTP 429), `plugin-fails` (at the download stage), `watchdog-restart-fails` (setting
  an auto-stop again after cancelling it cannot put the stop back on the runtime), `runtimes-fail`
  (runtimes cannot be listed), `update-available` and `update-check-fails` (the update check),
  `update-unsupported` (this copy cannot update itself), `update-download-fails`,
  `update-unverified` (the download fails its check), `update-install-fails` (installing an
  update; add `update-available`), `plugin-unloadable` (the plugins folder holds a plugin made
  for a newer version of the app) and `drive-consent-missed` (Colab does not get the first consent
  a run connecting Google Drive asks for, so the run asks again).
- Both accept `--flag value` or `--flag=value` and apply only when the mock is selected (add
  `--mock` to a release build of your own). A simulated A100 has 40 GB first and 80 GB on the next
  attempt, and the 80 GB one burns more: set a minimum GPU memory of 70 GB to watch the retry. Git
  plugin installs are not simulated.

Demo mode still reads and writes the normal settings file; set `COLAB_PLAYGROUND_CONFIG_DIR` to
another folder to keep experiments apart. A demo copy and a real one running side by side on that
file do not undo each other's changes, but each shows a change made in the other only from its
next start.

## Where things are stored

- **Settings:** `settings.json` in `<OS config dir>/colab-playground`: `%APPDATA%\colab-playground`
  on Windows, `~/Library/Application Support/colab-playground` on macOS,
  `${XDG_CONFIG_HOME:-~/.config}/colab-playground` on Linux. `COLAB_PLAYGROUND_CONFIG_DIR` replaces
  that folder (empty means unset). An unreadable file is moved aside as `settings.json.corrupt`.
  Settings → About shows the file and opens its folder.
- **Real-mode data** (not moved by that variable): `accounts.json` (no secrets), `ledger.json`
  (sessions the app started) and user plugins in `<OS data dir>/colab-playground` (the same folder
  as the settings on Windows and macOS, `${XDG_DATA_HOME:-~/.local/share}/colab-playground` on
  Linux). Per-account CLI state files are under `~/.local/share/colab-playground/accounts/` where
  the CLI runs (inside WSL on Windows; `$XDG_DATA_HOME` is honoured).
- **Sign-ins and the Hugging Face token:** the keyring where the CLI runs (inside WSL on Windows).
  On Windows the app keeps the WSL distribution running while it is open, so a password-protected
  keyring asks to be unlocked once after WSL starts rather than at every background refresh.
- **CLI location:** Settings → "Colab CLI location" picks the WSL distribution and, if detection
  fails, the path of `colab` (its Python interpreter is optional and otherwise found from it).
- **Logs** go to standard error; `RUST_LOG` replaces the default filter
  `warn,colab_playground=info`. Release builds on Windows open no console window.
- **The running copy:** `control-real.lock` and `control-mock.lock` mark it, and
  `control-real.json` or `control-mock.json`, which only you can read, tells
  [`ctl`](COMMAND_LINE.md) how to reach it; the app removes that file when it
  closes. They are in the real-mode data folder for the real backend and in the settings folder
  for demo data.
- **SSH key:** port forwarding leaves `~/.ssh/config` alone and creates `~/.ssh/id_ed25519` only
  when there is neither an ed25519 nor an ECDSA key.

## Closing the window

Closing the window leaves the app running with its icon in the system tray (the menu bar on
macOS): port forwards stay open, the spending cap and the balance floor are still checked, and
[`ctl`](COMMAND_LINE.md) and [`mcp`](COMMAND_LINE.md#control-from-an-mcp-client) still answer.
Runtimes keep billing as they would with the window open. The icon's menu opens the window again
as you left it, and so does starting the app again or, on macOS, clicking its Dock icon; on Windows
a left click on the icon opens it too. Only a secret you were typing has to be typed again.

- **To quit**, choose **Quit Colab Playground** in the icon's menu (or press Cmd+Q on macOS).
  While runtimes bill, the window opens and asks first.
- **To quit by closing the window** instead, turn off Settings → General → **Keep running in the
  tray** (**Keep running in the menu bar** on macOS). Closing then quits, asking first while
  runtimes bill.
- **On Linux** the icon needs a tray that takes StatusNotifierItem icons: KDE Plasma and most
  other desktops have one; GNOME needs the AppIndicator extension, which Ubuntu ships. Without
  one, closing the window quits, and the setting says so. Once a tray is there, turn the setting
  off and on again.

## Working with several accounts

Extending, forwarding and deploying need the runtime's account to be active; stopping works on
any saved account.

## Control from the command line

Scripts and AI agents can read and change what the running app shows with
`colab-playground ctl`, and agents that speak MCP with `colab-playground mcp`:
[COMMAND_LINE.md](COMMAND_LINE.md).
