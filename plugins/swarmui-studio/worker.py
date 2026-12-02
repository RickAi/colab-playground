#!/usr/bin/env python3
"""SwarmUI Studio (ComfyUI backend + Qwen-Image-2.1 BF16 + MiniMax H3 + Uncensored LoRAs) worker for Colab Playground."""

from __future__ import annotations

import json
import os
import shutil
import signal
import subprocess
import sys
import threading
import time
import urllib.request
from pathlib import Path
from typing import Any, Optional
from urllib.parse import unquote, urlparse

E = os.environ.get
RUN_DIR = Path(E("PLUGIN_RUN_DIR", "/root/.colab-playground/runs/manual"))
STATUS_FILE = Path(E("PLUGIN_STATUS_FILE", str(RUN_DIR / "status.json")))
HEARTBEAT = E("PLUGIN_HEARTBEAT", "")

PRESET_RAW = (E("PLUGIN_INPUT_PRESET", "qwen21_h3") or "qwen21_h3").strip()
PRESET = PRESET_RAW.split(" ", 1)[0].strip()
SWARM_PORT = int(float(E("PLUGIN_INPUT_PORT", "7801") or 7801))
COMFY_PORT = 8188
BG_MODEL_SYNC = E("PLUGIN_INPUT_BACKGROUND_MODEL_SYNC", "1") == "1"
EXTRA_LORAS = (E("PLUGIN_INPUT_EXTRA_LORAS", "") or "").strip()
HF_TOKEN = (E("PLUGIN_HF_TOKEN", "") or "").strip()

DOTNET_ROOT = Path("/root/.dotnet")
COMFY_DIR = Path("/content/ComfyUI")
SWARM_DIR = Path("/content/SwarmUI")
SWARM_DATA = SWARM_DIR / "Data"
SWARM_MODELS = SWARM_DIR / "Models"

BUILTIN_LORAS: dict[str, list[tuple[str, str, str]]] = {
    "qwen21": [
        (
            "chatrlabs/Qwen-Image-2.1-Uncensored-Omni-LoRA-v0.1",
            "main",
            "chatrlabs-omni-lora-v0.1-bf16.safetensors",
        ),
        (
            "f23gg/NSFW-LORA-Qwen-Image-2.1",
            "main",
            "NSFW Qwen Lora.safetensors",
        ),
    ],
    "h3": [
        (
            "Sentinel7/h3",
            "main",
            "2834417/3446189/HMNSFW-Extreme-Realism.safetensors",
        ),
    ],
}

_status_lock = threading.Lock()
_stop_event = threading.Event()
_sync_busy = threading.Event()
_child_procs: list[subprocess.Popen] = []


def log_step(msg: str) -> None:
    stamp = time.strftime("%H:%M:%S")
    print(f"[swarmui-studio {stamp}] {msg}", flush=True)


def touch_heartbeat() -> None:
    if not HEARTBEAT:
        return
    try:
        Path(HEARTBEAT).parent.mkdir(parents=True, exist_ok=True)
        Path(HEARTBEAT).write_text(str(int(time.time())), encoding="utf-8")
    except OSError:
        pass


def write_status(
    state: str,
    stage: str,
    message: str,
    progress: Optional[float] = None,
    outputs: Optional[dict[str, Any]] = None,
) -> None:
    payload: dict[str, Any] = {
        "state": state,
        "stage": stage,
        "message": message,
    }
    if progress is not None:
        payload["progress"] = max(0.0, min(1.0, float(progress)))
    if outputs:
        payload["outputs"] = outputs
    with _status_lock:
        STATUS_FILE.parent.mkdir(parents=True, exist_ok=True)
        tmp = STATUS_FILE.with_suffix(".tmp")
        tmp.write_text(json.dumps(payload, ensure_ascii=False), encoding="utf-8")
        os.replace(tmp, STATUS_FILE)


def _terminate_children() -> None:
    for proc in list(_child_procs):
        if proc is not None and proc.poll() is None:
            try:
                os.killpg(os.getpgid(proc.pid), signal.SIGTERM)
            except Exception:
                try:
                    proc.terminate()
                except Exception:
                    pass
    _child_procs.clear()


def fail(stage: str, message: str) -> None:
    log_step(f"FAILED ({stage}): {message}")
    write_status("failed", stage, message)
    _terminate_children()
    sys.exit(1)


def _on_sigterm(_signum: int, _frame: Any) -> None:
    _stop_event.set()
    _terminate_children()
    sys.exit(0)


def _kill_matching_procs(patterns: list[str]) -> None:
    my_pid = os.getpid()
    try:
        out = subprocess.check_output(["ps", "-eo", "pid,args"], text=True, timeout=5)
    except Exception:
        return
    killed: list[int] = []
    for line in out.splitlines()[1:]:
        parts = line.strip().split(None, 1)
        if len(parts) < 2:
            continue
        try:
            pid = int(parts[0])
        except ValueError:
            continue
        if pid == my_pid:
            continue
        cmd = parts[1]
        if any(p in cmd for p in patterns):
            try:
                os.kill(pid, signal.SIGTERM)
                killed.append(pid)
            except OSError:
                pass
    if killed:
        log_step(f"Stopped previous service process(es): {killed}")
        time.sleep(2)
        for pid in killed:
            try:
                os.kill(pid, signal.SIGKILL)
            except OSError:
                pass


def _install_pip_packages(args: list[str]) -> None:
    if shutil.which("uv"):
        subprocess.check_call(["uv", "pip", "install", "--system", "-q", *args])
    else:
        subprocess.check_call([sys.executable, "-m", "pip", "install", "-q", *args])


def _dotnet_bin() -> str:
    cand = DOTNET_ROOT / "dotnet"
    if cand.is_file():
        return str(cand)
    found = shutil.which("dotnet")
    return found or str(cand)


def _dotnet_env() -> dict[str, str]:
    env = os.environ.copy()
    env["DOTNET_ROOT"] = str(DOTNET_ROOT)
    env["PATH"] = f"{DOTNET_ROOT}:{env.get('PATH', '')}"
    env["DOTNET_CLI_TELEMETRY_OPTOUT"] = "1"
    env["DOTNET_NOLOGO"] = "1"
    return env


def _ensure_dotnet8() -> None:
    dn = _dotnet_bin()
    if Path(dn).is_file():
        try:
            out = subprocess.check_output([dn, "--list-sdks"], env=_dotnet_env(), text=True, timeout=15)
            if any(line.startswith("8.") for line in out.splitlines()):
                log_step(f".NET 8 SDK already installed: {out.strip().splitlines()[0]}")
                return
        except Exception:
            pass
    log_step("Installing .NET 8 SDK into /root/.dotnet ...")
    installer = Path("/tmp/dotnet-install.sh")
    urllib.request.urlretrieve("https://dot.net/v1/dotnet-install.sh", installer)
    installer.chmod(0o755)
    subprocess.check_call(
        ["bash", str(installer), "--channel", "8.0", "--install-dir", str(DOTNET_ROOT)],
        env=_dotnet_env(),
    )
    out = subprocess.check_output([_dotnet_bin(), "--version"], env=_dotnet_env(), text=True, timeout=15)
    log_step(f".NET SDK ready: {out.strip()}")


def _ensure_comfyui() -> None:
    if not (COMFY_DIR / "main.py").is_file():
        log_step("Cloning ComfyUI engine ...")
        subprocess.check_call(
            ["git", "clone", "--depth", "1", "https://github.com/Comfy-Org/ComfyUI.git", str(COMFY_DIR)]
        )
    else:
        log_step("ComfyUI already present at /content/ComfyUI.")
    req = COMFY_DIR / "requirements.txt"
    if req.is_file():
        log_step("Installing ComfyUI Python dependencies ...")
        _install_pip_packages(["-r", str(req), "huggingface_hub>=0.28.0", "hf_transfer", "requests", "safetensors"])
    else:
        _install_pip_packages(["huggingface_hub>=0.28.0", "hf_transfer", "requests", "safetensors"])


def _ensure_swarmui() -> None:
    if not (SWARM_DIR / "src" / "SwarmUI.csproj").is_file():
        log_step("Cloning SwarmUI ...")
        subprocess.check_call(
            ["git", "clone", "--depth", "1", "https://github.com/mcmonkeyprojects/SwarmUI.git", str(SWARM_DIR)]
        )
    else:
        log_step("SwarmUI already present at /content/SwarmUI.")

    dll = SWARM_DIR / "src" / "bin" / "live_release" / "SwarmUI.dll"
    if not dll.is_file():
        log_step("Building SwarmUI (Release, .NET 8) ...")
        subprocess.check_call(
            [
                _dotnet_bin(),
                "build",
                str(SWARM_DIR / "src" / "SwarmUI.csproj"),
                "--configuration",
                "Release",
                "-o",
                str(SWARM_DIR / "src" / "bin" / "live_release"),
            ],
            cwd=str(SWARM_DIR),
            env=_dotnet_env(),
        )
    else:
        log_step("SwarmUI Release binary already built.")


def _free_disk_gb(path: str = "/content") -> float:
    return shutil.disk_usage(path).free / (1024**3)


def _maybe_free_old_diffusers_cache(min_free_gb: float = 115.0) -> None:
    if _free_disk_gb("/content") >= min_free_gb:
        return
    old_hub = Path("/root/.cache/huggingface/hub")
    if old_hub.is_dir():
        log_step(
            f"Free disk {_free_disk_gb('/content'):.1f} GB < {min_free_gb:.0f} GB; clearing old diffusers cache at {old_hub} ..."
        )
        shutil.rmtree(old_hub, ignore_errors=True)
        log_step(f"Disk space after cleanup: {_free_disk_gb('/content'):.1f} GB free.")


def _configure_swarmui_and_comfy() -> None:
    for sub in (
        "Stable-Diffusion",
        "diffusion_models",
        "Lora",
        "VAE",
        "clip",
        "controlnet",
        "upscale_models",
        "embeddings",
        "clip_vision",
    ):
        (SWARM_MODELS / sub).mkdir(parents=True, exist_ok=True)
    SWARM_DATA.mkdir(parents=True, exist_ok=True)

    # Share all model folders between SwarmUI and ComfyUI (zero duplication!)
    (COMFY_DIR / "extra_model_paths.yaml").write_text(
        f"swarmui_shared:\n"
        f"  base_path: {SWARM_MODELS}\n"
        f"  checkpoints: Stable-Diffusion\n"
        f"  diffusion_models: |\n"
        f"    diffusion_models\n"
        f"    Stable-Diffusion\n"
        f"  loras: Lora\n"
        f"  vae: VAE\n"
        f"  text_encoders: clip\n"
        f"  clip: clip\n"
        f"  controlnet: controlnet\n"
        f"  upscale_models: upscale_models\n"
        f"  embeddings: embeddings\n"
        f"  clip_vision: clip_vision\n",
        encoding="utf-8",
    )

    # Pre-configure SwarmUI Settings.fds (skip first-run setup wizard, point to shared Models)
    settings_fds = SWARM_DATA / "Settings.fds"
    settings_fds.write_text(
        "IsInstalled: true\n"
        "Paths:\n"
        f"\tModelRoot: {SWARM_MODELS}\n"
        "\tSDModelFolder: Stable-Diffusion;diffusion_models\n"
        "\tSDLoraFolder: Lora\n"
        "\tSDVAEFolder: VAE\n"
        "\tSDClipFolder: clip\n"
        "\tSDControlNetsFolder: controlnet\n"
        "\tSDClipVisionFolder: clip_vision\n"
        "\tOutputPath: Output\n"
        "Network:\n"
        "\tHost: 127.0.0.1\n"
        f"\tPort: {SWARM_PORT}\n"
        "\tLaunchMode: none\n"
        "UI:\n"
        "\tAllowUnsafeOutpaths: false\n"
        "DefaultUser:\n"
        "\tTheme: modern_dark\n",
        encoding="utf-8",
    )

    # Pre-configure ComfyUI API backend in Backends.fds so SwarmUI connects automatically!
    backends_fds = SWARM_DATA / "Backends.fds"
    backends_fds.write_text(
        "0:\n"
        "\ttype: comfyui_api\n"
        "\tenabled: true\n"
        "\ttitle: Local ComfyUI (G4 96GB)\n"
        "\tsettings:\n"
        f"\t\tAddress: http://127.0.0.1:{COMFY_PORT}\n"
        "\t\tAllowWebsocket: true\n"
        "\t\tOverload: false\n",
        encoding="utf-8",
    )

    # Link SwarmUI's built-in ComfyUI custom nodes (SwarmComfyCommon / SwarmComfyExtra) into ComfyUI
    extra_nodes_root = SWARM_DIR / "src" / "BuiltinExtensions" / "ComfyUIBackend" / "ExtraNodes"
    comfy_custom = COMFY_DIR / "custom_nodes"
    comfy_custom.mkdir(parents=True, exist_ok=True)
    if extra_nodes_root.is_dir():
        for node_dir in extra_nodes_root.iterdir():
            if node_dir.is_dir():
                link = comfy_custom / node_dir.name
                if not link.exists():
                    link.symlink_to(node_dir)
                    log_step(f"Linked SwarmUI custom node: {node_dir.name}")

    # Install official MiniMax H3 ComfyUI workflow template into ComfyUI workflows dir
    wf_dir = COMFY_DIR / "user" / "default" / "workflows"
    wf_dir.mkdir(parents=True, exist_ok=True)
    tpl_url = "https://raw.githubusercontent.com/Comfy-Org/workflow_templates/main/templates/video_minimax_h3_t2v.json"
    try:
        with urllib.request.urlopen(tpl_url, timeout=30) as resp:
            tpl_bytes = resp.read()
        (wf_dir / "minimax_h3_t2v.json").write_bytes(tpl_bytes)
        log_step("Saved official minimax_h3_t2v.json workflow template.")
    except Exception as exc:
        log_step(f"Warning: could not fetch minimax_h3_t2v.json template: {exc}")


def _hf_download_fast(repo_id: str, filename: str, revision: str, local_dir: str) -> Path:
    from huggingface_hub import hf_hub_download
    from huggingface_hub.utils import disable_progress_bars

    disable_progress_bars()
    os.environ["HF_HOME"] = "/content/huggingface_cache"
    token_arg: Any = HF_TOKEN if HF_TOKEN else None
    try:
        os.environ["HF_HUB_ENABLE_HF_TRANSFER"] = "1"
        p = Path(
            hf_hub_download(
                repo_id=repo_id,
                filename=filename,
                revision=revision,
                local_dir=local_dir,
                token=token_arg,
            )
        )
    except Exception:
        os.environ["HF_HUB_ENABLE_HF_TRANSFER"] = "0"
        p = Path(
            hf_hub_download(
                repo_id=repo_id,
                filename=filename,
                revision=revision,
                local_dir=local_dir,
                token=token_arg,
            )
        )
    shutil.rmtree(Path(local_dir) / ".cache", ignore_errors=True)
    return p


def _parse_hf_lora_spec(raw: str) -> Optional[tuple[str, str, str]]:
    item = raw.strip()
    if not item:
        return None
    if item.startswith("http://") or item.startswith("https://"):
        parsed = urlparse(item)
        if parsed.netloc not in ("huggingface.co", "www.huggingface.co"):
            return None
        parts = [unquote(p) for p in parsed.path.strip("/").split("/") if p]
        if len(parts) < 2:
            return None
        repo_id = f"{parts[0]}/{parts[1]}"
        if len(parts) >= 4 and parts[2] in ("blob", "tree", "resolve", "raw"):
            rev = parts[3]
            subpath = "/".join(parts[4:])
        else:
            rev = "main"
            subpath = ""
        return repo_id, rev, subpath
    if ":" in item:
        repo_id, subpath = item.split(":", 1)
        return repo_id.strip(), "main", subpath.strip().strip("/")
    if "/" in item:
        return item.strip("/"), "main", ""
    return None


def _sync_loras() -> list[str]:
    from huggingface_hub import HfApi

    lora_dir = SWARM_MODELS / "Lora"
    lora_dir.mkdir(parents=True, exist_ok=True)
    specs: list[tuple[str, str, str]] = []
    if PRESET in ("qwen21_h3", "qwen21_only"):
        specs.extend(BUILTIN_LORAS["qwen21"])
    if PRESET in ("qwen21_h3", "h3_only"):
        specs.extend(BUILTIN_LORAS["h3"])

    api = HfApi(token=HF_TOKEN or None)
    for raw in [s.strip() for s in EXTRA_LORAS.split(",") if s.strip()]:
        parsed = _parse_hf_lora_spec(raw)
        if not parsed:
            continue
        repo_id, rev, subpath = parsed
        if subpath.lower().endswith(".safetensors"):
            specs.append((repo_id, rev, subpath))
        else:
            try:
                folder = subpath.rsplit("/", 1)[0] if ("." in subpath.rsplit("/", 1)[-1] and "/" in subpath) else subpath
                prefix = f"{folder.strip('/')}/" if folder.strip("/") else ""
                info = api.model_info(repo_id, revision=rev, files_metadata=False)
                for s in info.siblings:
                    if s.rfilename.lower().endswith(".safetensors") and (not prefix or s.rfilename.startswith(prefix)):
                        specs.append((repo_id, rev, s.rfilename))
            except Exception as exc:
                log_step(f"Warning: failed listing extra LoRA {raw}: {exc}")

    installed: list[str] = []
    for repo_id, rev, rf in specs:
        fname = os.path.basename(rf)
        dest = lora_dir / fname
        if dest.is_file() and dest.stat().st_size > 0:
            log_step(f"LoRA already present: {fname}")
            installed.append(fname)
            continue
        try:
            log_step(f"Downloading LoRA {repo_id}/{rf} -> {dest} ...")
            dl = _hf_download_fast(repo_id=repo_id, filename=rf, revision=rev, local_dir=str(lora_dir))
            if dl != dest:
                dl.replace(dest)
            installed.append(fname)
        except Exception as exc:
            log_step(f"Warning: LoRA download failed ({repo_id}/{rf}): {exc}")
    return installed


def _refresh_backends() -> None:
    import requests

    try:
        requests.get(f"http://127.0.0.1:{COMFY_PORT}/object_info", timeout=10)
    except Exception:
        pass
    try:
        r = requests.post(f"http://127.0.0.1:{SWARM_PORT}/API/GetNewSession", json={}, timeout=8)
        sid = r.json().get("session_id") if r.ok else None
        if sid:
            requests.post(
                f"http://127.0.0.1:{SWARM_PORT}/API/RefreshAllModelLists",
                json={"session_id": sid},
                timeout=15,
            )
            log_step("Refreshed SwarmUI model & LoRA lists.")
    except Exception:
        pass


def _sync_base_models(update_run_status: bool = False) -> None:
    if PRESET == "none":
        return
    from huggingface_hub import HfApi, get_hf_file_metadata, hf_hub_url

    _sync_busy.set()
    try:
        tasks: list[dict[str, Any]] = []
        dir_map = {
            "diffusion_models": SWARM_MODELS / "diffusion_models",
            "vae": SWARM_MODELS / "VAE",
            "text_encoders": SWARM_MODELS / "clip",
            "clip": SWARM_MODELS / "clip",
            "loras": SWARM_MODELS / "Lora",
            "checkpoints": SWARM_MODELS / "Stable-Diffusion",
        }

        if PRESET in ("qwen21_h3", "qwen21_only"):
            qwen_repo = "Comfy-Org/Qwen-Image-2.1"
            qwen_rev = "a8342359c61979b06a8dafb1a47991fe1f30e994"
            qwen_files = [
                ("diffusion_models/qwen_image_2.1_bf16.safetensors", SWARM_MODELS / "diffusion_models" / "qwen_image_2.1_bf16.safetensors"),
                ("text_encoders/qwen3vl_8b_bf16.safetensors", SWARM_MODELS / "clip" / "qwen3vl_8b_bf16.safetensors"),
                ("vae/qwen_image_2.1_vae_bf16.safetensors", SWARM_MODELS / "VAE" / "qwen_image_2.1_vae_bf16.safetensors"),
            ]
            info = HfApi(token=HF_TOKEN or None).model_info(qwen_repo, revision=qwen_rev, files_metadata=True)
            sizes = {f.rfilename: (f.size or 0) for f in info.siblings}
            for rf, target in qwen_files:
                tasks.append({
                    "label": target.name,
                    "repo_id": qwen_repo,
                    "revision": info.sha,
                    "filename": rf,
                    "target": target,
                    "expected_size": sizes.get(rf, 0),
                })

        if PRESET in ("qwen21_h3", "h3_only"):
            wf_path = COMFY_DIR / "user" / "default" / "workflows" / "minimax_h3_t2v.json"
            if wf_path.is_file():
                wf = json.loads(wf_path.read_text(encoding="utf-8"))
                all_nodes = list(wf.get("nodes", []))
                for sg in wf.get("definitions", {}).get("subgraphs", []):
                    all_nodes.extend(sg.get("nodes", []))
                seen: set[str] = set()
                for node in all_nodes:
                    for m in node.get("properties", {}).get("models", []):
                        url = m.get("url", "")
                        if not url or m.get("name") in seen:
                            continue
                        seen.add(m["name"])
                        parsed = urlparse(url)
                        parts = [unquote(x) for x in parsed.path.strip("/").split("/") if x]
                        if len(parts) < 5 or parts[2] not in ("resolve", "blob", "raw"):
                            continue
                        repo_id = f"{parts[0]}/{parts[1]}"
                        rev = parts[3]
                        rf = "/".join(parts[4:])
                        target_dir = dir_map.get(m.get("directory", "diffusion_models"), SWARM_MODELS / "diffusion_models")
                        target = target_dir / m["name"]
                        try:
                            meta = get_hf_file_metadata(hf_hub_url(repo_id, rf, revision=rev))
                            exp_sz = meta.size or 0
                        except Exception:
                            exp_sz = 0
                        tasks.append({
                            "label": m["name"],
                            "repo_id": repo_id,
                            "revision": rev,
                            "filename": rf,
                            "target": target,
                            "expected_size": exp_sz,
                        })

        total = len(tasks)
        for idx, item in enumerate(tasks, start=1):
            target: Path = item["target"]
            exp_sz: int = item["expected_size"]
            gib = exp_sz / (1024**3) if exp_sz else 0.0
            label = item["label"]

            if target.is_file() and (exp_sz <= 0 or target.stat().st_size == exp_sz):
                log_step(f"[{idx}/{total}] {label} already present.")
                continue

            free_gb = _free_disk_gb("/content")
            if exp_sz > 0 and free_gb * (1024**3) < exp_sz + 512 * 1024 * 1024:
                log_step(f"Warning: low disk ({free_gb:.1f} GB free) for {label} ({gib:.1f} GB), skipping.")
                continue

            msg = f"[{idx}/{total}] Downloading {label} ({gib:.1f} GiB) ..."
            log_step(msg)
            if update_run_status:
                write_status("running", "models", msg, progress=(idx - 1) / max(1, total))

            target.parent.mkdir(parents=True, exist_ok=True)
            dl = _hf_download_fast(
                repo_id=item["repo_id"],
                filename=item["filename"],
                revision=item["revision"],
                local_dir=str(target.parent),
            )
            if dl != target:
                dl.replace(target)
            _refresh_backends()

        _refresh_backends()
        log_step(f"All {total}/{total} SwarmUI + ComfyUI model weights are ready!")
        if update_run_status:
            write_status("running", "models", f"All {total}/{total} models synced", progress=1.0)
    finally:
        _sync_busy.clear()


def _wait_http(url: str, timeout_s: int = 180) -> bool:
    deadline = time.time() + timeout_s
    while time.time() < deadline:
        try:
            with urllib.request.urlopen(url, timeout=3) as r:
                if r.status < 500:
                    return True
        except Exception:
            pass
        time.sleep(2)
    return False


def _heartbeat_loop(setup_done: threading.Event) -> None:
    while not _stop_event.wait(30.0):
        if not setup_done.is_set() or _sync_busy.is_set():
            touch_heartbeat()
            continue
        try:
            with urllib.request.urlopen(f"http://127.0.0.1:{COMFY_PORT}/queue", timeout=3) as r:
                data = json.loads(r.read().decode())
                if data.get("queue_running") or data.get("queue_pending"):
                    touch_heartbeat()
        except Exception:
            pass


def main() -> None:
    signal.signal(signal.SIGTERM, _on_sigterm)
    signal.signal(signal.SIGINT, _on_sigterm)

    setup_done = threading.Event()
    threading.Thread(target=_heartbeat_loop, args=(setup_done,), daemon=True).start()
    touch_heartbeat()

    # Stage 1: Install .NET 8, ComfyUI & SwarmUI
    write_status("running", "install", "Stopping old services & installing .NET 8 / ComfyUI / SwarmUI ...", progress=0.05)
    _kill_matching_procs([
        "media_server:app",
        "open-webui serve",
        "SwarmUI.dll",
        "/content/ComfyUI/main.py",
    ])
    _maybe_free_old_diffusers_cache(115.0)
    try:
        _ensure_dotnet8()
        write_status("running", "install", "Installing ComfyUI engine ...", progress=0.35)
        _ensure_comfyui()
        write_status("running", "install", "Building SwarmUI (.NET 8 Release) ...", progress=0.65)
        _ensure_swarmui()
    except Exception as exc:
        fail("install", f"Install failed: {exc}")

    # Stage 2: Configure SwarmUI + ComfyUI shared models & workflows
    write_status("running", "configure", "Configuring SwarmUI + ComfyUI backend & shared model paths ...", progress=0.2)
    try:
        _configure_swarmui_and_comfy()
        write_status("running", "configure", "Syncing built-in uncensored LoRAs ...", progress=0.6)
        loras = _sync_loras()
        log_step(f"Preloaded LoRAs ({len(loras)}): {loras}")
    except Exception as exc:
        fail("configure", f"Configuration failed: {exc}")

    # Stage 3: Start ComfyUI engine & SwarmUI workbench
    write_status("running", "server", "Starting ComfyUI engine on 127.0.0.1:8188 ...", progress=0.2)
    comfy_log = open("/content/SwarmUI/comfyui-engine.log", "wb")
    comfy_proc = subprocess.Popen(
        [sys.executable, str(COMFY_DIR / "main.py"), "--listen", "127.0.0.1", "--port", str(COMFY_PORT)],
        cwd=str(COMFY_DIR),
        stdout=comfy_log,
        stderr=subprocess.STDOUT,
        start_new_session=True,
    )
    _child_procs.append(comfy_proc)
    if not _wait_http(f"http://127.0.0.1:{COMFY_PORT}/system_stats", timeout_s=180):
        fail("server", "ComfyUI engine failed to start on port 8188. Check /content/SwarmUI/comfyui-engine.log")
    log_step("ComfyUI engine is online on 127.0.0.1:8188.")

    write_status("running", "server", f"Starting SwarmUI workbench on 127.0.0.1:{SWARM_PORT} ...", progress=0.6)
    swarm_log = open("/content/SwarmUI/swarmui-live.log", "wb")
    swarm_dll = SWARM_DIR / "src" / "bin" / "live_release" / "SwarmUI.dll"
    swarm_proc = subprocess.Popen(
        [
            _dotnet_bin(),
            str(swarm_dll),
            "--launch_mode",
            "none",
            "--host",
            "127.0.0.1",
            "--port",
            str(SWARM_PORT),
            "--data_dir",
            str(SWARM_DATA),
        ],
        cwd=str(SWARM_DIR),
        env=_dotnet_env(),
        stdout=swarm_log,
        stderr=subprocess.STDOUT,
        start_new_session=True,
    )
    _child_procs.append(swarm_proc)
    if not _wait_http(f"http://127.0.0.1:{SWARM_PORT}/", timeout_s=120):
        fail("server", f"SwarmUI failed to start on port {SWARM_PORT}. Check /content/SwarmUI/swarmui-live.log")
    log_step(f"SwarmUI workbench is online on 127.0.0.1:{SWARM_PORT}.")

    # Stage 4: Sync base models (sync or background)
    if BG_MODEL_SYNC:
        write_status("running", "models", "Starting background BF16 model sync ...", progress=0.5)
        threading.Thread(target=_sync_base_models, kwargs={"update_run_status": False}, daemon=True).start()
    else:
        _sync_base_models(update_run_status=True)

    setup_done.set()
    outputs = {
        "preset": PRESET,
        "swarmui_port": SWARM_PORT,
        "comfyui_port": COMFY_PORT,
        "models_dir": str(SWARM_MODELS),
        "loras_preloaded": ", ".join(loras) if loras else "none",
        "model_sync": "background" if BG_MODEL_SYNC else "complete",
    }
    write_status("ready", "models", f"SwarmUI Studio ready on port {SWARM_PORT} (ComfyUI backend connected)", progress=1.0, outputs=outputs)
    log_step(f"READY! SwarmUI on 127.0.0.1:{SWARM_PORT}, ComfyUI on 127.0.0.1:{COMFY_PORT}.")

    while not _stop_event.is_set():
        if swarm_proc.poll() is not None:
            fail("server", f"SwarmUI exited unexpectedly (code {swarm_proc.returncode})")
        if comfy_proc.poll() is not None:
            fail("server", f"ComfyUI engine exited unexpectedly (code {comfy_proc.returncode})")
        time.sleep(5)


if __name__ == "__main__":
    main()
