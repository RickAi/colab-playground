#!/usr/bin/env python3
"""SwarmUI Studio (ComfyUI backend + Qwen-Image-2.1 BF16 + MiniMax H3 + Uncensored LoRAs) worker for Colab Playground."""

from __future__ import annotations

import base64
import json
import zlib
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


QWEN21_WORKFLOW_JSON = r"""{
  "last_node_id": 8,
  "last_link_id": 9,
  "nodes": [
    {
      "id": 1,
      "type": "UNETLoader",
      "pos": [
        60,
        80
      ],
      "size": [
        340,
        82
      ],
      "inputs": [],
      "outputs": [
        {
          "name": "MODEL",
          "type": "MODEL",
          "links": [
            1
          ]
        }
      ],
      "widgets_values": [
        "qwen_image_2.1_bf16.safetensors",
        "default"
      ]
    },
    {
      "id": 2,
      "type": "LoraLoaderModelOnly",
      "pos": [
        440,
        80
      ],
      "size": [
        340,
        82
      ],
      "inputs": [
        {
          "name": "model",
          "type": "MODEL",
          "link": 1
        }
      ],
      "outputs": [
        {
          "name": "MODEL",
          "type": "MODEL",
          "links": [
            2
          ]
        }
      ],
      "widgets_values": [
        "chatrlabs-omni-lora-v0.1-bf16.safetensors",
        0.85
      ]
    },
    {
      "id": 3,
      "type": "CLIPLoader",
      "pos": [
        60,
        220
      ],
      "size": [
        340,
        106
      ],
      "inputs": [],
      "outputs": [
        {
          "name": "CLIP",
          "type": "CLIP",
          "links": [
            3
          ]
        }
      ],
      "widgets_values": [
        "qwen3vl_8b_bf16.safetensors",
        "qwen_image",
        "default"
      ]
    },
    {
      "id": 4,
      "type": "VAELoader",
      "pos": [
        60,
        380
      ],
      "size": [
        340,
        58
      ],
      "inputs": [],
      "outputs": [
        {
          "name": "VAE",
          "type": "VAE",
          "links": [
            4,
            8
          ]
        }
      ],
      "widgets_values": [
        "qwen_image_2.1_vae_bf16.safetensors"
      ]
    },
    {
      "id": 5,
      "type": "TextEncodeQwenImage21",
      "pos": [
        440,
        220
      ],
      "size": [
        420,
        240
      ],
      "inputs": [
        {
          "name": "clip",
          "type": "CLIP",
          "link": 3
        },
        {
          "name": "vae",
          "type": "VAE",
          "link": 4
        }
      ],
      "outputs": [
        {
          "name": "positive",
          "type": "CONDITIONING",
          "links": [
            5
          ]
        },
        {
          "name": "negative",
          "type": "CONDITIONING",
          "links": [
            6
          ]
        },
        {
          "name": "latent",
          "type": "LATENT",
          "links": [
            7
          ]
        }
      ],
      "widgets_values": [
        "cinematic candid portrait of a young woman in a sunlit modern studio, natural skin texture, shallow depth of field, 85mm lens",
        "",
        1024
      ]
    },
    {
      "id": 6,
      "type": "KSampler",
      "pos": [
        920,
        120
      ],
      "size": [
        315,
        262
      ],
      "inputs": [
        {
          "name": "model",
          "type": "MODEL",
          "link": 2
        },
        {
          "name": "positive",
          "type": "CONDITIONING",
          "link": 5
        },
        {
          "name": "negative",
          "type": "CONDITIONING",
          "link": 6
        },
        {
          "name": "latent_image",
          "type": "LATENT",
          "link": 7
        }
      ],
      "outputs": [
        {
          "name": "LATENT",
          "type": "LATENT",
          "links": [
            9
          ]
        }
      ],
      "widgets_values": [
        42,
        "randomize",
        40,
        1.0,
        "euler",
        "simple",
        1.0
      ]
    },
    {
      "id": 7,
      "type": "VAEDecode",
      "pos": [
        1280,
        180
      ],
      "size": [
        210,
        46
      ],
      "inputs": [
        {
          "name": "samples",
          "type": "LATENT",
          "link": 9
        },
        {
          "name": "vae",
          "type": "VAE",
          "link": 8
        }
      ],
      "outputs": [
        {
          "name": "IMAGE",
          "type": "IMAGE",
          "links": [
            10
          ]
        }
      ]
    },
    {
      "id": 8,
      "type": "SaveImage",
      "pos": [
        1530,
        120
      ],
      "size": [
        320,
        320
      ],
      "inputs": [
        {
          "name": "images",
          "type": "IMAGE",
          "link": 10
        }
      ],
      "outputs": [],
      "widgets_values": [
        "QwenImage21"
      ]
    }
  ],
  "links": [
    [
      1,
      1,
      0,
      2,
      0,
      "MODEL"
    ],
    [
      2,
      2,
      0,
      6,
      0,
      "MODEL"
    ],
    [
      3,
      3,
      0,
      5,
      0,
      "CLIP"
    ],
    [
      4,
      4,
      0,
      5,
      1,
      "VAE"
    ],
    [
      5,
      5,
      0,
      6,
      1,
      "CONDITIONING"
    ],
    [
      6,
      5,
      1,
      6,
      2,
      "CONDITIONING"
    ],
    [
      7,
      5,
      2,
      6,
      3,
      "LATENT"
    ],
    [
      8,
      4,
      0,
      7,
      1,
      "VAE"
    ],
    [
      9,
      6,
      0,
      7,
      0,
      "LATENT"
    ],
    [
      10,
      7,
      0,
      8,
      0,
      "IMAGE"
    ]
  ],
  "groups": [],
  "config": {},
  "extra": {},
  "version": 0.4
}"""

QWEN_TO_H3_WORKFLOW_Z64 = (
    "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"
)


def _decode_qwen_to_h3_workflow() -> str:
    return zlib.decompress(base64.b64decode(QWEN_TO_H3_WORKFLOW_Z64)).decode("utf-8")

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

    # Install 3 prebuilt ComfyUI workflows into ComfyUI workflows dir
    wf_dir = COMFY_DIR / "user" / "default" / "workflows"
    wf_dir.mkdir(parents=True, exist_ok=True)
    (wf_dir / "1-Qwen-Image-2.1.json").write_text(QWEN21_WORKFLOW_JSON, encoding="utf-8")
    try:
        (wf_dir / "3-Qwen-Image-to-H3-Video.json").write_text(_decode_qwen_to_h3_workflow(), encoding="utf-8")
    except Exception as exc:
        log_step(f"Warning: could not write 3-Qwen-Image-to-H3-Video.json: {exc}")

    tpl_url = "https://raw.githubusercontent.com/Comfy-Org/workflow_templates/main/templates/video_minimax_h3_t2v.json"
    try:
        with urllib.request.urlopen(tpl_url, timeout=30) as resp:
            tpl_bytes = resp.read()
        (wf_dir / "minimax_h3_t2v.json").write_bytes(tpl_bytes)
        (wf_dir / "2-MiniMax-H3-Video.json").write_bytes(tpl_bytes)
        log_step("Saved 3 preset ComfyUI workflows (Qwen-Image-2.1, MiniMax-H3, Qwen-Image-to-H3).")
    except Exception as exc:
        log_step(f"Warning: could not fetch minimax_h3_t2v.json template: {exc}")


def _seed_swarmui_workflows_and_presets() -> None:
    """Register the 3 ComfyUI workflows in SwarmUI Quick Load + 4 Generate-tab presets."""
    import requests

    try:
        r = requests.post(f"http://127.0.0.1:{SWARM_PORT}/API/GetNewSession", json={}, timeout=10)
        sid = r.json().get("session_id") if r.ok else None
        if not sid:
            return
    except Exception as exc:
        log_step(f"Warning: SwarmUI session init failed for preset seeding: {exc}")
        return

    wf_dir = COMFY_DIR / "user" / "default" / "workflows"
    wf_specs = [
        ("1-Qwen-Image-2.1", wf_dir / "1-Qwen-Image-2.1.json", "Qwen-Image-2.1 BF16 + LoRA (40 steps, CFG 1.0, native TextEncodeQwenImage21 latent)"),
        ("2-MiniMax-H3-Video", wf_dir / "2-MiniMax-H3-Video.json", "MiniMax-H3 INT8 + 8-Step Turbo Video + Audio generation"),
        ("3-Qwen-Image-to-H3-Video", wf_dir / "3-Qwen-Image-to-H3-Video.json", "Qwen-Image-2.1 Native Edit -> MiniMax-H3 Adaptive Image-to-Video"),
    ]
    for name, path, desc in wf_specs:
        if not path.is_file():
            continue
        try:
            res = requests.post(
                f"http://127.0.0.1:{SWARM_PORT}/API/ComfySaveWorkflow",
                json={
                    "session_id": sid,
                    "name": name,
                    "workflow": path.read_text(encoding="utf-8"),
                    "prompt": "{}",
                    "custom_params": "{}",
                    "param_values": "{}",
                    "image": "",
                    "description": desc,
                    "enable_in_simple": False,
                },
                timeout=15,
            )
            if res.ok:
                log_step(f"Registered SwarmUI Comfy workflow: {name}")
        except Exception as exc:
            log_step(f"Warning: failed registering SwarmUI workflow {name}: {exc}")

    presets = [
        (
            "1-Qwen21-Uncensored-Omni",
            "Qwen-Image-2.1 BF16 + chatrlabs Omni LoRA (40 steps, CFG 1.0, 928x1216)",
            {
                "model": "qwen_image_2.1_bf16.safetensors",
                "steps": "40",
                "cfgscale": "1",
                "width": "928",
                "height": "1216",
                "loras": "chatrlabs-omni-lora-v0.1-bf16",
                "loraweights": "0.85",
                "vae": "qwen_image_2.1_vae_bf16.safetensors",
            },
        ),
        (
            "2-Qwen21-NSFW-f23gg",
            "Qwen-Image-2.1 BF16 + f23gg NSFW LoRA (40 steps, CFG 1.0, 928x1216)",
            {
                "model": "qwen_image_2.1_bf16.safetensors",
                "steps": "40",
                "cfgscale": "1",
                "width": "928",
                "height": "1216",
                "loras": "NSFW Qwen Lora",
                "loraweights": "0.85",
                "vae": "qwen_image_2.1_vae_bf16.safetensors",
            },
        ),
        (
            "3-MiniMax-H3-8Step-Turbo",
            "MiniMax-H3 INT8 + 8-Step Turbo LoRA + HMNSFW Realism (Fast HD Video)",
            {
                "model": "minimax_h3_fl2va_pruned_int8_convrot.safetensors",
                "steps": "8",
                "cfgscale": "1",
                "width": "640",
                "height": "864",
                "loras": "minimax_h3_fl2v_turbo_8step_v1.0_comfyui_bf16,HMNSFW-Extreme-Realism",
                "loraweights": "1,0.85",
                "vae": "minimax_h3_video_vae_int8_convrot.safetensors",
            },
        ),
        (
            "4-MiniMax-H3-Quality-HMNSFW",
            "MiniMax-H3 INT8 + HMNSFW Extreme Realism (25 steps Quality Video)",
            {
                "model": "minimax_h3_fl2va_pruned_int8_convrot.safetensors",
                "steps": "25",
                "cfgscale": "1",
                "width": "640",
                "height": "864",
                "loras": "HMNSFW-Extreme-Realism",
                "loraweights": "0.85",
                "vae": "minimax_h3_video_vae_int8_convrot.safetensors",
            },
        ),
    ]
    for title, desc, pmap in presets:
        try:
            requests.post(
                f"http://127.0.0.1:{SWARM_PORT}/API/AddNewPreset",
                json={"session_id": sid, "title": title, "description": desc, "param_map": pmap, "is_edit": False},
                timeout=10,
            )
        except Exception:
            pass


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
    _seed_swarmui_workflows_and_presets()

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
