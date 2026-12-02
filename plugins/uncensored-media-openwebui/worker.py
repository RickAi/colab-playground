#!/usr/bin/env python3
"""All-in-One Conversational Uncensored Image + LoRA + Video Studio (Open WebUI).

Upgraded for NVIDIA G4 (96 GB VRAM):
- Multi-model GPU LRU resident pool (keeps multiple image + video models on GPU at once)
  plus System RAM hot cache (2-4s restore instead of disk reload when VRAM budget is full).
- Pre-downloaded custom Hugging Face LoRAs + chat hot-swapping (--lora / --lora-scale / --lora off).
- Seamless Image -> Video chaining:
  * `--last` in any video/edit model reuses the last generated image automatically.
  * `studio-t2i-to-video` generates a high-res image (+ LoRA) and feeds it straight into
    the video model, returning BOTH image and playable H.264 MP4 in one chat bubble.
- `/status` and `/loras` chat commands for instant VRAM/pool/LoRA inspection.
"""

from __future__ import annotations

import json
import os
import re
import secrets
import shutil
import signal
import subprocess
import sys
import threading
import time
from pathlib import Path
from typing import Any, Optional

E = os.environ.get
RUN_DIR = Path(E("PLUGIN_RUN_DIR", "/root/.colab-playground/runs/manual"))
STATUS_FILE = Path(E("PLUGIN_STATUS_FILE", str(RUN_DIR / "status.json")))
HEARTBEAT = E("PLUGIN_HEARTBEAT", "")

PRELOAD_RAW = (E("PLUGIN_INPUT_PRELOAD_BUNDLE", "none") or "none").strip()
PRELOAD_BUNDLE = PRELOAD_RAW.split(" ", 1)[0].strip()
EXTRA_LORAS_RAW = (E("PLUGIN_INPUT_EXTRA_LORAS", "") or "").strip()
DEFAULT_AR = (E("PLUGIN_INPUT_DEFAULT_AR", "3:4") or "3:4").strip()
ADMIN_EMAIL = (E("PLUGIN_INPUT_ADMIN_EMAIL", "rick@example.com") or "rick@example.com").strip()
ADMIN_PASSWORD = (E("PLUGIN_INPUT_ADMIN_PASSWORD", "") or "").strip()
OW_PORT = int(float(E("PLUGIN_INPUT_WEBUI_PORT", "8081") or 8081))
API_PORT = int(float(E("PLUGIN_INPUT_API_PORT", "8000") or 8000))
HF_TOKEN = (E("PLUGIN_HF_TOKEN", "") or "").strip()

OW_ROOT = Path("/content/open-webui")
OW_ENV = OW_ROOT / "venv312"
MEDIA_ROOT = Path("/content/media-studio")
MEDIA_OUT = MEDIA_ROOT / "outputs"
LORA_DIR = MEDIA_ROOT / "loras"
OPENWEBUI_VERSION = "0.12.3"

API_HOST = "127.0.0.1"
OW_HOST = "127.0.0.1"

BUNDLE_MODELS: dict[str, list[str]] = {
    "none": [],
    "g4-qwen-h3": ["qwen-image-2.1-uncensored", "minimax-h3-uncensored"],
    "g4-gold": ["qwen-image-2.1-uncensored", "wan2.2-ti2v-5b"],
    "g4-fast": ["z-image-turbo", "wan2.2-ti2v-5b"],
    "g4-triple": ["qwen-image-2.1-uncensored", "sdxl-nsfw-uncensored", "wan2.2-ti2v-5b"],
    "g4-14b": ["qwen-image-2.1-uncensored", "wan2.2-i2v-a14b"],
}

_status_lock = threading.Lock()
_stop_event = threading.Event()
_child_procs: list[subprocess.Popen] = []


def log_step(msg: str) -> None:
    stamp = time.strftime("%H:%M:%S")
    print(f"[media-studio {stamp}] {msg}", flush=True)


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


def query_gpu() -> dict[str, Any]:
    if not shutil.which("nvidia-smi"):
        return {"available": False, "name": "CPU", "vram_used_mb": 0.0, "vram_total_mb": 0.0}
    try:
        out = subprocess.check_output(
            [
                "nvidia-smi",
                "--query-gpu=name,memory.used,memory.total",
                "--format=csv,noheader,nounits",
            ],
            text=True,
            timeout=5,
        ).strip()
        parts = [p.strip() for p in out.splitlines()[0].split(",")]
        return {
            "available": True,
            "name": parts[0],
            "vram_used_mb": float(parts[1]),
            "vram_total_mb": float(parts[2]),
        }
    except Exception:
        return {"available": False, "name": "CPU", "vram_used_mb": 0.0, "vram_total_mb": 0.0}


def ensure_media_packages() -> None:
    MEDIA_ROOT.mkdir(parents=True, exist_ok=True)
    MEDIA_OUT.mkdir(parents=True, exist_ok=True)
    LORA_DIR.mkdir(parents=True, exist_ok=True)
    ok_file = MEDIA_ROOT / "deps-v3.ok"
    if ok_file.is_file():
        log_step("Reusing installed diffusers & gateway dependencies.")
        return

    # Fix Colab's preinstalled torchao 0.10.0 which breaks peft/diffusers load_lora_weights
    # ("Found version 0.10.0, but only versions above 0.16.0 are supported").
    uv = shutil.which("uv")
    log_step("Upgrading/cleaning incompatible preinstalled torchao for LoRA loading...")
    if uv:
        r = subprocess.run([uv, "pip", "install", "--system", "-q", "-U", "torchao>=0.16.0"], check=False)
        if r.returncode != 0:
            subprocess.run([uv, "pip", "uninstall", "--system", "-q", "torchao"], check=False)
    else:
        r = subprocess.run([sys.executable, "-m", "pip", "install", "-q", "-U", "torchao>=0.16.0"], check=False)
        if r.returncode != 0:
            subprocess.run([sys.executable, "-m", "pip", "uninstall", "-y", "-q", "torchao"], check=False)

    pkgs = [
        "git+https://github.com/huggingface/diffusers.git",
        "transformers>=4.49.0",
        "accelerate>=1.2.0",
        "safetensors",
        "peft>=0.15.0",
        "sentencepiece",
        "protobuf",
        "ftfy",
        "imageio",
        "imageio-ffmpeg",
        "fastapi",
        "uvicorn[standard]",
        "pillow",
        "requests",
        "huggingface_hub",
        "hf_transfer",
    ]
    log_step("Installing latest diffusers (main) & FastAPI media gateway packages...")
    if uv:
        subprocess.run([uv, "pip", "install", "--system", "-q", *pkgs], check=True)
    else:
        subprocess.run([sys.executable, "-m", "pip", "install", "-q", *pkgs], check=True)
    ok_file.write_text("ok\n", encoding="utf-8")


def download_extra_loras() -> list[str]:
    if not EXTRA_LORAS_RAW:
        return []
    from huggingface_hub import HfApi, hf_hub_download

    os.environ["HF_HUB_ENABLE_HF_TRANSFER"] = "1"
    token_arg: Any = HF_TOKEN if HF_TOKEN else False
    items = [s.strip() for s in re.split(r"[\n,;]+", EXTRA_LORAS_RAW) if s.strip()]
    saved: list[str] = []
    for item in items:
        try:
            m_url = re.match(
                r"^https?://huggingface\.co/([^/]+/[^/]+)/(?:blob|resolve)/[^/]+/(.+\.safetensors)$",
                item,
            )
            if m_url:
                repo, filename = m_url.group(1), m_url.group(2)
            elif ":" in item and not item.startswith("http"):
                repo, filename = item.split(":", 1)
                repo, filename = repo.strip(), filename.strip()
            else:
                repo = item.rstrip("/")
                info = HfApi(token=token_arg).model_info(repo)
                cands = [s.rfilename for s in info.siblings if s.rfilename.endswith(".safetensors")]
                if not cands:
                    log_step(f"LoRA repo {repo} has no .safetensors files, skipping.")
                    continue
                filename = cands[0]
            log_step(f"Downloading LoRA {repo}/{filename}...")
            local = hf_hub_download(repo_id=repo, filename=filename, token=token_arg)
            dest = LORA_DIR / Path(filename).name
            shutil.copy2(local, dest)
            saved.append(dest.name)
            log_step(f"Installed LoRA: {dest.name}")
        except Exception as exc:
            log_step(f"Warning: failed to download LoRA '{item}': {exc}")
    return saved


def ensure_openwebui_installed() -> None:
    OW_ROOT.mkdir(parents=True, exist_ok=True)
    ok_file = OW_ROOT / "install.ok"
    if ok_file.is_file() and (OW_ENV / "bin" / "open-webui").is_file():
        log_step("Reusing existing Open WebUI venv.")
        return

    uv = shutil.which("uv")
    if not uv:
        log_step("Installing uv...")
        subprocess.run(
            "curl -LsSf https://astral.sh/uv/install.sh | sh",
            shell=True,
            check=True,
        )
        uv = str(Path.home() / ".local" / "bin" / "uv")

    log_step("Creating Python 3.12 venv for Open WebUI...")
    subprocess.run([uv, "venv", str(OW_ENV), "--python", "3.12"], check=True)
    log_step(f"Installing open-webui=={OPENWEBUI_VERSION}...")
    subprocess.run(
        [
            uv,
            "pip",
            "install",
            "--python",
            str(OW_ENV / "bin" / "python"),
            f"open-webui=={OPENWEBUI_VERSION}",
        ],
        check=True,
    )
    ok_file.write_text(f"{OPENWEBUI_VERSION}\n", encoding="utf-8")


MEDIA_SERVER_CODE = r'''#!/usr/bin/env python3
"""OpenAI-compatible Multi-Model Resident Image + LoRA + Video Studio Gateway."""

from __future__ import annotations

import asyncio
import base64
import gc
import inspect
import io
import json
import os
import queue
import re
import subprocess
import tempfile
import threading
import time
import uuid
from collections import OrderedDict
from pathlib import Path
from typing import Any, Callable, Optional

import torch
from fastapi import FastAPI, HTTPException, Request
from fastapi.responses import JSONResponse, StreamingResponse
from PIL import Image

os.environ.setdefault("HF_HUB_ENABLE_HF_TRANSFER", "1")
os.environ.setdefault("PYTORCH_CUDA_ALLOC_CONF", "expandable_segments:True")
HF_TOKEN = os.environ.get("HF_TOKEN") or None
DEFAULT_AR = os.environ.get("MEDIA_DEFAULT_AR", "3:4")
OUT_DIR = Path(os.environ.get("MEDIA_OUT_DIR", "/content/media-studio/outputs"))
LORA_DIR = Path(os.environ.get("MEDIA_LORA_DIR", "/content/media-studio/loras"))
OUT_DIR.mkdir(parents=True, exist_ok=True)
LORA_DIR.mkdir(parents=True, exist_ok=True)

AR_IMAGE = {
    "1:1": (1024, 1024),
    "3:4": (928, 1216),
    "4:3": (1216, 928),
    "9:16": (832, 1472),
    "16:9": (1472, 832),
}

AR_VIDEO = {
    "1:1": (512, 512),
    "3:4": (480, 640),
    "4:3": (640, 480),
    "9:16": (480, 832),
    "16:9": (832, 480),
}

# MiniMax-H3 native high-res canvas (all multiples of 32; sharper than 480p Wan2.2-5B)
AR_VIDEO_H3 = {
    "1:1": (768, 768),
    "3:4": (640, 864),
    "4:3": (864, 640),
    "9:16": (576, 1024),
    "16:9": (1024, 576),
}

MODELS: dict[str, dict[str, Any]] = {
    "studio-qwen-h3": {
        "repo": "composite",
        "kind": "t2i2v",
        "img_model": "qwen-image-2.1-uncensored",
        "vid_model": "minimax-h3-uncensored",
        "est_gb": 0.0,
        "desc": "终极一条龙：Qwen-Image-2.1 (+LoRA) -> MiniMax H3 (+HMNSFW LoRA)",
    },
    "studio-t2i-to-video": {
        "repo": "composite",
        "kind": "t2i2v",
        "img_model": "qwen-image-2.1-uncensored",
        "vid_model": "wan2.2-ti2v-5b",
        "est_gb": 0.0,
        "desc": "一条龙：生图 (+LoRA) -> Wan2.2-TI2V-5B 动态视频",
    },
    "qwen-image-2.1-uncensored": {
        "repo": "Qwen/Qwen-Image-2.1",
        "lora_repo": "chatrlabs/Qwen-Image-2.1-Uncensored-Omni-LoRA-v0.1",
        "lora_weight": "chatrlabs-omni-lora-v0.1-bf16.safetensors",
        "kind": "t2i",
        "steps": 40,
        "guidance": 1.0,
        "lora_scale": 0.85,
        "est_gb": 30.0,
        "desc": "Qwen-Image-2.1 + chatrlabs 未审查 BF16 LoRA（官方 40 步 CFG=1.0 对齐 ComfyUI 画质）",
    },
    "qwen-image-2.1-nsfw-lora": {
        "repo": "Qwen/Qwen-Image-2.1",
        "lora_repo": "f23gg/NSFW-LORA-Qwen-Image-2.1",
        "lora_weight": "NSFW Qwen Lora.safetensors",
        "kind": "t2i",
        "steps": 40,
        "guidance": 1.0,
        "lora_scale": 0.85,
        "est_gb": 30.0,
        "desc": "Qwen-Image-2.1 + f23gg 热门 NSFW LoRA（官方 40 步 CFG=1.0 对齐 ComfyUI 画质）",
    },
    "minimax-h3-uncensored": {
        "repo": "MiniMaxAI/MiniMax-H3",
        "loader": "minimax_h3",
        "force_cpu_offload": True,
        "lora_repo": "Sentinel7/h3",
        "lora_weight": "2834417/3446189/HMNSFW-Extreme-Realism.safetensors",
        "kind": "ti2v",
        "steps": 25,
        "guidance": 0.0,
        "lora_scale": 0.85,
        "frames": 124,
        "fps": 24,
        "est_gb": 72.0,
        "desc": "MiniMax H3 + HMNSFW-Extreme-Realism LoRA（高清 5-15 秒文生/图生视频，支持 --last）[G4 96GB]",
    },
    "z-image-turbo": {
        "repo": "Tongyi-MAI/Z-Image-Turbo",
        "kind": "t2i",
        "steps": 9,
        "guidance": 0.0,
        "est_gb": 17.0,
        "desc": "Z-Image-Turbo (极速 8 步中英文文生图)",
    },
    "qwen-image-edit-2511": {
        "repo": "Qwen/Qwen-Image-Edit-2511",
        "kind": "i2i",
        "steps": 24,
        "guidance": 4.0,
        "est_gb": 30.0,
        "desc": "Qwen-Image-Edit-2511 (传图或 --last 对话修图)",
    },
    "sdxl-nsfw-uncensored": {
        "repo": "Heartsync/NSFW-Uncensored",
        "kind": "t2i",
        "steps": 24,
        "guidance": 6.5,
        "est_gb": 7.5,
        "desc": "SDXL NSFW Uncensored (3 秒极速无审查文生图)",
    },
    "wan2.2-ti2v-5b": {
        "repo": "Wan-AI/Wan2.2-TI2V-5B-Diffusers",
        "kind": "ti2v",
        "steps": 28,
        "guidance": 5.0,
        "frames": 49,
        "fps": 16,
        "est_gb": 20.0,
        "desc": "Wan2.2-TI2V-5B (文生视频 / 传图或 --last 图生视频)",
    },
    "wan2.1-t2v-1.3b": {
        "repo": "Wan-AI/Wan2.1-T2V-1.3B-Diffusers",
        "kind": "t2v",
        "steps": 28,
        "guidance": 5.0,
        "frames": 49,
        "fps": 16,
        "est_gb": 9.0,
        "desc": "Wan2.1-T2V-1.3B (轻量高速文生视频)",
    },
    "wan2.2-t2v-a14b": {
        "repo": "Wan-AI/Wan2.2-T2V-A14B-Diffusers",
        "kind": "t2v",
        "steps": 28,
        "guidance": 4.0,
        "frames": 49,
        "fps": 16,
        "est_gb": 52.0,
        "desc": "Wan2.2-T2V-A14B (14B MoE 旗舰文生视频 [G4 96GB])",
    },
    "wan2.2-i2v-a14b": {
        "repo": "Wan-AI/Wan2.2-I2V-A14B-Diffusers",
        "kind": "i2v",
        "steps": 28,
        "guidance": 4.0,
        "frames": 49,
        "fps": 16,
        "est_gb": 52.0,
        "desc": "Wan2.2-I2V-A14B (14B MoE 旗舰图生视频，支持 --last [G4 96GB])",
    },
}

_lock = threading.Lock()
_gpu_pool: OrderedDict[str, Any] = OrderedDict()
_ram_pool: OrderedDict[str, Any] = OrderedDict()
_pipe_lora: dict[str, str] = {}
_last_image: Optional[Image.Image] = None
_last_image_meta: str = ""
_busy = False

app = FastAPI(title="Uncensored Multi-Model Media Studio Gateway")


def _vram_total_gb() -> float:
    if not torch.cuda.is_available():
        return 0.0
    try:
        return torch.cuda.get_device_properties(0).total_memory / (1024**3)
    except Exception:
        return 24.0


def _vram_used_gb() -> float:
    if not torch.cuda.is_available():
        return 0.0
    try:
        return torch.cuda.memory_allocated(0) / (1024**3)
    except Exception:
        return 0.0


def _gpu_budget_gb() -> float:
    total = _vram_total_gb()
    if total <= 0:
        return 0.0
    # Leave ~18-20 GB headroom on G4 96GB for diffusion activations & VAE decode
    return max(12.0, total - max(18.0, total * 0.20))


def _enable_pipe_offload(pipe: Any, model_id: str, emit: Optional[Callable[[str], None]] = None) -> None:
    cm = getattr(pipe, "_cpg_cm", None)
    if cm is not None and hasattr(cm, "enable_auto_cpu_offload"):
        cm.enable_auto_cpu_offload(device="cuda", memory_reserve_margin="8GB")
        msg = f"🧠 已为 `{model_id}` 启用 ModularPipeline 自动显存调度（ComponentsManager auto_cpu_offload）"
        print(f"[media-gateway] {msg}", flush=True)
        if emit:
            emit(msg)
        return
    if hasattr(pipe, "enable_model_cpu_offload"):
        pipe.enable_model_cpu_offload()
        msg = f"🧠 已为 `{model_id}` 启用按阶段显存调度（model_cpu_offload）"
        print(f"[media-gateway] {msg}", flush=True)
        if emit:
            emit(msg)
        return
    raise RuntimeError(f"Pipeline `{model_id}` ({type(pipe).__name__}) does not support CPU offload")


def _evict_lru_to_ram(needed_gb: float) -> None:
    budget = _gpu_budget_gb()
    while _gpu_pool:
        current_est = sum(MODELS[m]["est_gb"] for m in _gpu_pool)
        if current_est + needed_gb <= budget:
            break
        old_id, old_pipe = _gpu_pool.popitem(last=False)
        print(f"[media-gateway] Moving {old_id} GPU -> RAM hot cache...", flush=True)
        try:
            cm = getattr(old_pipe, "_cpg_cm", None)
            if cm is not None and hasattr(cm, "disable_auto_cpu_offload"):
                cm.disable_auto_cpu_offload()
            else:
                old_pipe.to("cpu")
            _ram_pool[old_id] = old_pipe
            _ram_pool.move_to_end(old_id)
            while len(_ram_pool) > 2:
                drop_id, _ = _ram_pool.popitem(last=False)
                print(f"[media-gateway] Dropping {drop_id} from RAM cache.", flush=True)
        except Exception as exc:
            print(f"[media-gateway] Evict warning for {old_id}: {exc}", flush=True)
        gc.collect()
        if torch.cuda.is_available():
            torch.cuda.empty_cache()


def _free_disk_gb(path: str = "/root/.cache/huggingface") -> float:
    import shutil as _shutil

    p = Path(path)
    while not p.exists() and p != p.parent:
        p = p.parent
    return _shutil.disk_usage(p).free / (1024**3)


def _ensure_disk_space(min_free_gb: float, keep_repos: set[str], emit: Optional[Callable[[str], None]] = None) -> None:
    if _free_disk_gb() >= min_free_gb:
        return
    try:
        from huggingface_hub import scan_cache_dir

        info = scan_cache_dir()
        evictable = sorted(
            [r for r in info.repos if r.repo_id not in keep_repos],
            key=lambda r: r.last_accessed,
        )
        for repo in evictable:
            if _free_disk_gb() >= min_free_gb:
                break
            revs = [rev.commit_hash for rev in repo.revisions]
            if revs:
                if emit:
                    emit(f"🧹 磁盘空间不足，自动清理未用缓存 `{repo.repo_id}` ({repo.size_on_disk / 1024**3:.1f} GB)...")
                info.delete_revisions(*revs).execute()
        for inc in Path("/root/.cache/huggingface/hub").rglob("*.incomplete"):
            try:
                inc.unlink()
            except OSError:
                pass
    except Exception as exc:
        print(f"[media-gateway] Disk cleanup warning: {exc}", flush=True)


def load_pipeline(model_id: str, emit: Optional[Callable[[str], None]] = None) -> Any:
    def _say(msg: str) -> None:
        print(f"[media-gateway] {msg}", flush=True)
        if emit:
            emit(msg)

    if model_id not in MODELS or MODELS[model_id]["kind"] == "t2i2v":
        raise ValueError(f"Invalid direct model: {model_id}")

    if model_id in _gpu_pool:
        _gpu_pool.move_to_end(model_id)
        _say(f"⚡ 模型 `{model_id}` 已常驻 GPU，零等待切换")
        return _gpu_pool[model_id]

    cfg = MODELS[model_id]
    needed = float(cfg.get("est_gb", 20.0))
    total_vram = _vram_total_gb()
    _evict_lru_to_ram(needed)

    if model_id in _ram_pool:
        pipe = _ram_pool.pop(model_id)
        _say(f"🔄 正在从系统内存热缓存恢复 `{model_id}` 到 GPU...")
        if torch.cuda.is_available():
            if not cfg.get("force_cpu_offload") and total_vram >= needed + 12.0:
                pipe.to("cuda")
            else:
                _enable_pipe_offload(pipe, model_id, emit=emit)
        _gpu_pool[model_id] = pipe
        _say(f"✅ `{model_id}` 已恢复到 GPU")
        return pipe

    repo = cfg["repo"]
    keep_repos = {repo}
    if cfg.get("lora_repo"):
        keep_repos.add(cfg["lora_repo"])
    for m in list(_gpu_pool.keys()) + list(_ram_pool.keys()):
        if m in MODELS:
            keep_repos.add(MODELS[m]["repo"])
            if MODELS[m].get("lora_repo"):
                keep_repos.add(MODELS[m]["lora_repo"])
    _ensure_disk_space(max(45.0, needed * 1.4), keep_repos, emit=emit)

    dtype = torch.bfloat16 if torch.cuda.is_available() and torch.cuda.is_bf16_supported() else torch.float16
    _say(f"📦 正在下载/加载 `{model_id}` ({repo})，当前磁盘剩余 {_free_disk_gb():.1f} GB...")

    if cfg.get("loader") == "minimax_h3":
        from diffusers.modular_pipelines import ComponentsManager, ModularPipeline

        cm = ComponentsManager()
        mp_kwargs: dict[str, Any] = {"workflow": "fl2va", "components_manager": cm}
        if HF_TOKEN:
            mp_kwargs["token"] = HF_TOKEN
        pipe = ModularPipeline.from_pretrained(repo, **mp_kwargs)
        load_comp_kwargs: dict[str, Any] = {"dtype": dtype}
        if HF_TOKEN:
            load_comp_kwargs["token"] = HF_TOKEN
        pipe.load_components(**load_comp_kwargs)
        pipe._cpg_cm = cm
        if getattr(pipe, "text_encoder", None) is None or (
            getattr(pipe, "transformer", None) is None and getattr(pipe, "transformer_ref", None) is None
        ):
            raise RuntimeError(
                f"MiniMax-H3 组件加载不完整（剩余磁盘 {_free_disk_gb():.1f} GB），请清理缓存后重试"
            )
    else:
        from diffusers import DiffusionPipeline

        kwargs: dict[str, Any] = {"dtype": dtype}
        if HF_TOKEN:
            kwargs["token"] = HF_TOKEN
        if model_id == "sdxl-nsfw-uncensored":
            kwargs["safety_checker"] = None
            kwargs["requires_safety_checker"] = False

        try:
            pipe = DiffusionPipeline.from_pretrained(repo, **kwargs)
        except TypeError:
            kwargs["torch_dtype"] = kwargs.pop("dtype")
            pipe = DiffusionPipeline.from_pretrained(repo, **kwargs)
        if hasattr(pipe, "safety_checker"):
            pipe.safety_checker = None

    if cfg.get("lora_repo"):
        try:
            _say(f"🧩 正在加载默认未审查 LoRA `{cfg['lora_weight']}`...")
            pipe.load_lora_weights(
                cfg["lora_repo"],
                weight_name=cfg["lora_weight"],
                token=HF_TOKEN,
            )
            _pipe_lora[model_id] = f"{cfg['lora_weight']} (default)"
        except Exception as exc:
            _say(f"⚠️ 默认 LoRA 加载失败（已回退底座权重）：{exc}")

    _say(f"🚀 正在将 `{model_id}` 载入 GPU（{total_vram:.0f} GB VRAM）...")
    if torch.cuda.is_available():
        if not cfg.get("force_cpu_offload") and total_vram >= needed + 12.0:
            pipe.to("cuda")
        else:
            _enable_pipe_offload(pipe, model_id, emit=emit)
        if hasattr(pipe, "vae") and hasattr(pipe.vae, "enable_tiling"):
            try:
                pipe.vae.enable_tiling()
            except Exception:
                pass

    _gpu_pool[model_id] = pipe
    _say(f"✅ `{model_id}` 加载完成，当前常驻 GPU：{list(_gpu_pool.keys())}")
    return pipe


def _available_loras() -> list[Path]:
    return sorted(LORA_DIR.glob("*.safetensors"))


def _apply_chat_lora(pipe: Any, model_id: str, lora_arg: Optional[str], lora_scale: float) -> str:
    if not lora_arg:
        return _pipe_lora.get(model_id, "none")
    if lora_arg.lower() in ("off", "none", "clear"):
        if hasattr(pipe, "unload_lora_weights"):
            try:
                pipe.unload_lora_weights()
            except Exception:
                pass
        _pipe_lora[model_id] = "off"
        return "off"

    # Match local downloaded LoRA first
    chosen_local: Optional[Path] = None
    low = lora_arg.lower()
    for p in _available_loras():
        if p.name.lower() == low or p.stem.lower() == low or low in p.name.lower():
            chosen_local = p
            break

    if hasattr(pipe, "unload_lora_weights"):
        try:
            pipe.unload_lora_weights()
        except Exception:
            pass

    if chosen_local is not None:
        pipe.load_lora_weights(str(chosen_local.parent), weight_name=chosen_local.name)
        label = f"{chosen_local.name} (scale={lora_scale})"
    elif ":" in lora_arg:
        repo, weight = lora_arg.split(":", 1)
        pipe.load_lora_weights(repo.strip(), weight_name=weight.strip(), token=HF_TOKEN)
        label = f"{weight.strip()} (scale={lora_scale})"
    else:
        pipe.load_lora_weights(lora_arg, token=HF_TOKEN)
        label = f"{lora_arg} (scale={lora_scale})"

    if hasattr(pipe, "fuse_lora"):
        pass
    _pipe_lora[model_id] = label
    return label


def _extract_prompt_and_image(messages: list[dict[str, Any]]) -> tuple[str, Optional[Image.Image]]:
    prompt_parts: list[str] = []
    image: Optional[Image.Image] = None
    for msg in reversed(messages):
        if msg.get("role") != "user":
            continue
        content = msg.get("content", "")
        if isinstance(content, str):
            prompt_parts.append(content.strip())
        elif isinstance(content, list):
            for item in content:
                if not isinstance(item, dict):
                    continue
                if item.get("type") == "text":
                    prompt_parts.append(str(item.get("text", "")).strip())
                elif item.get("type") == "image_url" and image is None:
                    url = (item.get("image_url") or {}).get("url", "")
                    if url.startswith("data:image") and "," in url:
                        raw = base64.b64decode(url.split(",", 1)[1])
                        image = Image.open(io.BytesIO(raw)).convert("RGB")
        break
    return " ".join(p for p in prompt_parts if p).strip(), image


def _parse_directives(raw_prompt: str, cfg: dict[str, Any]) -> dict[str, Any]:
    ar = DEFAULT_AR
    steps = int(cfg.get("steps", 20))
    guidance = float(cfg.get("guidance", 4.0))
    frames = int(cfg.get("frames", 49))
    seed = int.from_bytes(os.urandom(4), "big") % (2**31 - 1)
    neg = ""
    use_last = False
    lora: Optional[str] = None
    lora_scale = 0.85
    img_model = cfg.get("img_model", "qwen-image-2.1-uncensored")
    vid_model = cfg.get("vid_model", "wan2.2-ti2v-5b")

    text = raw_prompt
    if re.search(r"(?:^|\s)--last(?:\s|$)", text):
        use_last = True
        text = re.sub(r"(?:^|\s)--last(?:\s|$)", " ", text).strip()

    for flag, pattern in [
        ("ar", r"--ar\s+([0-9]+:[0-9]+)"),
        ("steps", r"--steps\s+(\d+)"),
        ("guidance", r"--guidance\s+([0-9.]+)"),
        ("frames", r"--frames\s+(\d+)"),
        ("seed", r"--seed\s+(\d+)"),
        ("lora_scale", r"--lora-scale\s+([0-9.]+)"),
        ("lora", r"--lora\s+(\S+)"),
        ("img_model", r"--img-model\s+(\S+)"),
        ("vid_model", r"--vid-model\s+(\S+)"),
    ]:
        m = re.search(pattern, text)
        if m:
            val = m.group(1)
            if flag == "ar" and val in AR_IMAGE:
                ar = val
            elif flag == "steps":
                steps = max(4, min(60, int(val)))
            elif flag == "guidance":
                guidance = max(0.0, min(15.0, float(val)))
            elif flag == "frames":
                frames = max(17, min(360, int(val)))
            elif flag == "seed":
                seed = int(val)
            elif flag == "lora_scale":
                lora_scale = max(0.0, min(2.0, float(val)))
            elif flag == "lora":
                lora = val
            elif flag == "img_model" and val in MODELS:
                img_model = val
            elif flag == "vid_model" and val in MODELS:
                vid_model = val
            text = (text[: m.start()] + text[m.end() :]).strip()

    m_neg = re.search(r"--neg\s+(.+)$", text)
    if m_neg:
        neg = m_neg.group(1).strip()
        text = text[: m_neg.start()].strip()

    return {
        "prompt": text or raw_prompt,
        "ar": ar,
        "steps": steps,
        "guidance": guidance,
        "frames": frames,
        "seed": seed,
        "neg": neg,
        "use_last": use_last,
        "lora": lora,
        "lora_scale": lora_scale,
        "img_model": img_model,
        "vid_model": vid_model,
    }


def _is_openwebui_meta_task(prompt: str) -> bool:
    head = prompt.lstrip()[:160]
    return (
        head.startswith("### Task:")
        or "Generate a concise, 3-5 word title" in prompt
        or "Generate 1-3 broad tags categorizing" in prompt
        or "Suggest 3-5 relevant follow-up questions" in prompt
    )


def _encode_mp4_h264(frames: Any, fps: int) -> bytes:
    from diffusers.utils import export_to_video

    with tempfile.TemporaryDirectory() as td:
        raw_mp4 = Path(td) / "raw.mp4"
        out_mp4 = Path(td) / "out.mp4"
        export_to_video(frames, str(raw_mp4), fps=fps)
        if subprocess.run(["which", "ffmpeg"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode == 0:
            res = subprocess.run(
                [
                    "ffmpeg",
                    "-y",
                    "-i",
                    str(raw_mp4),
                    "-c:v",
                    "libx264",
                    "-pix_fmt",
                    "yuv420p",
                    "-movflags",
                    "+faststart",
                    "-crf",
                    "18",
                    str(out_mp4),
                ],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            if res.returncode == 0 and out_mp4.is_file():
                return out_mp4.read_bytes()
        return raw_mp4.read_bytes()


def _status_markdown() -> str:
    loras = [p.name for p in _available_loras()]
    return (
        f"### Media Studio 显存与模型池状态\n"
        f"- **GPU 显存**: `{_vram_used_gb():.1f} / {_vram_total_gb():.1f} GB`（常驻预算 `{_gpu_budget_gb():.1f} GB`）\n"
        f"- **当前常驻 GPU 模型（0 秒切换）**: `{list(_gpu_pool.keys()) or ['无']}`\n"
        f"- **系统内存热缓存（2-4 秒切回）**: `{list(_ram_pool.keys()) or ['无']}`\n"
        f"- **已下载自定义 LoRA**: `{loras or ['无（也可聊天直接 --lora owner/repo:file.safetensors）']}`\n"
        f"- **最近生成首帧 (`--last`)**: `{_last_image_meta or '暂无'}`\n"
        f"- **常用指令**: `--ar 9:16` · `--steps 20` · `--frames 49` · `--seed 42` · `--last` · `--lora 名称 --lora-scale 0.8` · `--lora off`"
    )


def _filter_pipe_kwargs(pipe: Any, kwargs: dict[str, Any]) -> dict[str, Any]:
    sig = inspect.signature(pipe.__call__)
    params = sig.parameters
    out = dict(kwargs)
    if "guidance_scale" in out and "guidance_scale" not in params and "true_cfg_scale" in params:
        out["true_cfg_scale"] = out.pop("guidance_scale")
    if any(p.kind == inspect.Parameter.VAR_KEYWORD for p in params.values()):
        return out
    return {k: v for k, v in out.items() if k in params}


def _make_step_cb(total_steps: int, t0: float, emit: Optional[Callable[[str], None]], every: int = 2):
    if not emit:
        return None

    def _cb(_pipe: Any, step: int, _timestep: Any, callback_kwargs: dict[str, Any]) -> dict[str, Any]:
        cur = step + 1
        if cur == 1 or cur == total_steps or cur % every == 0:
            pct = int(round(cur * 100.0 / max(1, total_steps)))
            emit(f"🎨 推理进度：Step {cur}/{total_steps}（{pct}% · 已耗时 {time.time() - t0:.1f}s）")
        return callback_kwargs

    return _cb


def _generate_image_locked(
    model_id: str,
    opts: dict[str, Any],
    ref_image: Optional[Image.Image],
    emit: Optional[Callable[[str], None]] = None,
) -> tuple[Image.Image, str, str]:
    global _last_image, _last_image_meta
    cfg = MODELS[model_id]
    kind = cfg["kind"]
    t0 = time.time()
    pipe = load_pipeline(model_id, emit=emit)
    lora_label = _apply_chat_lora(pipe, model_id, opts.get("lora"), float(opts.get("lora_scale", 0.85)))
    gen_device = "cuda" if torch.cuda.is_available() else "cpu"
    generator = torch.Generator(device=gen_device).manual_seed(opts["seed"])
    w, h = AR_IMAGE.get(opts["ar"], (896, 1152))
    steps = opts["steps"] if "--steps" in opts.get("_raw", "") else int(cfg.get("steps", opts["steps"]))
    guidance = float(cfg.get("guidance", opts["guidance"]))

    if emit:
        emit(f"🖌️ 开始生图 `{model_id}`（{w}x{h}, {steps} 步, Seed={opts['seed']}）...")

    call_kwargs: dict[str, Any] = {
        "prompt": opts["prompt"],
        "num_inference_steps": steps,
        "generator": generator,
    }
    if kind == "i2i" and ref_image is not None:
        call_kwargs["image"] = ref_image
    else:
        call_kwargs["width"] = w
        call_kwargs["height"] = h
    if guidance >= 0:
        call_kwargs["guidance_scale"] = guidance
    # QwenImage*Pipeline only activates true_cfg_scale when negative_prompt is non-empty.
    # For CFG-distilled models (guidance <= 1.0, e.g. Qwen-Image-2.1), keep true_cfg_scale=1.0 with no negative_prompt.
    if opts["neg"]:
        call_kwargs["negative_prompt"] = opts["neg"]
    elif guidance > 1.0:
        call_kwargs["negative_prompt"] = " "
    has_active_lora = _pipe_lora.get(model_id, "none") not in ("none", "off")
    if has_active_lora:
        eff_scale = (
            float(opts["lora_scale"])
            if "--lora-scale" in opts.get("_raw", "")
            else float(cfg.get("lora_scale", opts.get("lora_scale", 0.85)))
        )
        sig_params = inspect.signature(pipe.__call__).parameters
        if "attention_kwargs" in sig_params:
            call_kwargs["attention_kwargs"] = {"scale": eff_scale}
        elif "cross_attention_kwargs" in sig_params:
            call_kwargs["cross_attention_kwargs"] = {"scale": eff_scale}
    step_cb = _make_step_cb(steps, t0, emit, every=max(1, steps // 4))
    if step_cb is not None:
        call_kwargs["callback_on_step_end"] = step_cb

    result = pipe(**_filter_pipe_kwargs(pipe, call_kwargs))

    img = result.images[0].convert("RGB")
    fname = f"{int(time.time())}_{model_id}_{opts['seed']}.png"
    img.save(OUT_DIR / fname)
    _last_image = img
    _last_image_meta = f"{fname} ({img.width}x{img.height}, {model_id})"
    buf = io.BytesIO()
    img.save(buf, format="PNG")
    b64 = base64.b64encode(buf.getvalue()).decode("ascii")
    dt = time.time() - t0
    md = (
        f"![generated](data:image/png;base64,{b64})\n\n"
        f"**生图**: `{model_id}` | **LoRA**: `{lora_label}` | **尺寸**: `{img.width}x{img.height}` | "
        f"**步数**: `{steps}` | **Seed**: `{opts['seed']}` | **耗时**: `{dt:.1f}s` "
        f"（后续切视频模型可直接加 `--last` 接此图）"
    )
    return img, md, fname


def _encode_animated_webp(frames: Any, fps: int) -> bytes:
    import numpy as np

    pil_frames: list[Image.Image] = []
    for f in frames:
        if isinstance(f, Image.Image):
            pil_frames.append(f.convert("RGB"))
        else:
            arr = np.asarray(f)
            if arr.dtype != np.uint8:
                if arr.max() <= 1.05:
                    arr = (arr.clip(0.0, 1.0) * 255.0).round().astype(np.uint8)
                else:
                    arr = arr.clip(0, 255).astype(np.uint8)
            pil_frames.append(Image.fromarray(arr).convert("RGB"))
    # Keep inline animated WebP compact & smooth for long 24fps videos (full fps is preserved in MP4)
    stride = 2 if len(pil_frames) > 70 else 1
    preview_frames = pil_frames[::stride]
    effective_fps = max(1.0, fps / stride)
    buf = io.BytesIO()
    preview_frames[0].save(
        buf,
        format="WEBP",
        save_all=True,
        append_images=preview_frames[1:],
        duration=max(30, int(round(1000.0 / effective_fps))),
        loop=0,
        quality=86,
        method=4,
    )
    return buf.getvalue()


def _generate_video_locked(
    model_id: str,
    opts: dict[str, Any],
    ref_image: Optional[Image.Image],
    emit: Optional[Callable[[str], None]] = None,
) -> str:
    cfg = MODELS[model_id]
    kind = cfg["kind"]
    t0 = time.time()
    pipe = load_pipeline(model_id, emit=emit)
    lora_label = _apply_chat_lora(pipe, model_id, opts.get("lora"), float(opts.get("lora_scale", 0.85)))
    gen_device = "cuda" if torch.cuda.is_available() else "cpu"
    generator = torch.Generator(device=gen_device).manual_seed(opts["seed"])
    ar_map = AR_VIDEO_H3 if cfg.get("loader") == "minimax_h3" else AR_VIDEO
    w, h = ar_map.get(opts["ar"], (640, 864) if cfg.get("loader") == "minimax_h3" else (480, 832))
    steps = opts["steps"] if "--steps" in opts.get("_raw", "") else int(cfg.get("steps", opts["steps"]))
    guidance = float(cfg.get("guidance", opts["guidance"]))
    frames_n = opts["frames"] if "--frames" in opts.get("_raw", "") else int(cfg.get("frames", opts["frames"]))
    if cfg.get("loader") == "minimax_h3":
        frames_n = max(124, min(345, frames_n))

    if emit:
        emit(f"🎬 开始生视频 `{model_id}`（{w}x{h}, {frames_n} 帧, {steps} 步, LoRA={lora_label}）...")

    if cfg.get("loader") == "minimax_h3":
        w = max(256, (w // 32) * 32)
        h = max(256, (h // 32) * 32)
        call_kwargs: dict[str, Any] = {
            "prompt": opts["prompt"],
            "num_inference_steps": steps,
            "num_frames": frames_n,
            "generator": generator,
            "width": w,
            "height": h,
            "output_type": "pil",
            "output": "videos",
        }
        if _pipe_lora.get(model_id, "none") not in ("none", "off"):
            eff_scale = (
                float(opts["lora_scale"])
                if "--lora-scale" in opts.get("_raw", "")
                else float(cfg.get("lora_scale", opts.get("lora_scale", 0.85)))
            )
            call_kwargs["attention_kwargs"] = {"scale": eff_scale}
        if ref_image is not None:
            call_kwargs["image"] = ref_image.convert("RGB").resize((w, h), Image.Resampling.LANCZOS)
        videos = pipe(**call_kwargs)
        frames = videos[0] if isinstance(videos, (list, tuple)) else videos
    else:
        call_kwargs = {
            "prompt": opts["prompt"],
            "num_inference_steps": steps,
            "guidance_scale": guidance,
            "num_frames": frames_n,
            "generator": generator,
        }
        if ref_image is not None and kind in ("i2v", "ti2v"):
            call_kwargs["image"] = ref_image.convert("RGB").resize((w, h), Image.Resampling.LANCZOS)
        else:
            call_kwargs["width"] = w
            call_kwargs["height"] = h
        if opts["neg"]:
            call_kwargs["negative_prompt"] = opts["neg"]
        step_cb = _make_step_cb(steps, t0, emit, every=max(2, steps // 7))
        if step_cb is not None:
            call_kwargs["callback_on_step_end"] = step_cb
        result = pipe(**_filter_pipe_kwargs(pipe, call_kwargs))
        frames = result.frames[0]

    if emit:
        emit("🎞️ 推理完成，正在编码动态 WebP 预览与高清 H.264 MP4...")
    fps = int(cfg.get("fps", 16))
    mp4_bytes = _encode_mp4_h264(frames, fps)
    fname = f"{int(time.time())}_{model_id}_{opts['seed']}.mp4"
    (OUT_DIR / fname).write_bytes(mp4_bytes)
    webp_bytes = _encode_animated_webp(frames, fps)
    b64 = base64.b64encode(webp_bytes).decode("ascii")
    dt = time.time() - t0
    return (
        f"![video](data:image/webp;base64,{b64})\n\n"
        f"**生视频**: `{model_id}` | **LoRA**: `{lora_label}` | **分辨率**: `{w}x{h}` | **帧数**: `{frames_n}` ({fps} fps) | "
        f"**Seed**: `{opts['seed']}` | **耗时**: `{dt:.1f}s` | 原版 MP4 已保存至 `/content/media-studio/outputs/{fname}`"
    )


def run_generation(
    model_id: str,
    prompt: str,
    ref_image: Optional[Image.Image],
    emit: Optional[Callable[[str], None]] = None,
) -> str:
    global _busy
    if prompt.strip().lower() in ("/status", "/loras", "/help"):
        return _status_markdown()

    cfg = MODELS[model_id]
    opts = _parse_directives(prompt, cfg)
    opts["_raw"] = prompt
    kind = cfg["kind"]

    if ref_image is None and opts["use_last"] and _last_image is not None:
        ref_image = _last_image

    if kind in ("i2i", "i2v") and ref_image is None:
        return (
            f"模型 `{model_id}` 需要一张参考图：请直接在 Open WebUI 聊天框**上传/粘贴图片**，"
            f"或先用生图模型生成一张图，再在提示词里加上 `--last` 自动引用上一张图。"
        )

    if _lock.locked() and emit:
        emit("⏳ 前面还有一个任务正在占用 GPU，排队等待中...")

    with _lock:
        _busy = True
        try:
            if kind == "t2i2v":
                img, img_md, _ = _generate_image_locked(opts["img_model"], opts, ref_image, emit=emit)
                vid_md = _generate_video_locked(opts["vid_model"], opts, img, emit=emit)
                return f"{img_md}\n\n---\n\n{vid_md}"
            if kind in ("t2i", "i2i"):
                _, md, _ = _generate_image_locked(model_id, opts, ref_image, emit=emit)
                return md
            return _generate_video_locked(model_id, opts, ref_image, emit=emit)
        finally:
            _busy = False


@app.get("/health")
def health() -> dict[str, Any]:
    return {
        "status": "ok",
        "gpu_resident": list(_gpu_pool.keys()),
        "ram_cached": list(_ram_pool.keys()),
        "busy": _busy,
    }


@app.post("/internal/preload")
async def preload_models(request: Request):
    body = await request.json()
    mids = body.get("models") or []
    loaded = []
    errors = {}
    with _lock:
        for mid in mids:
            if mid in MODELS and MODELS[mid]["kind"] != "t2i2v":
                try:
                    load_pipeline(mid)
                    loaded.append(mid)
                except Exception as exc:
                    print(f"[media-gateway] Preload {mid} failed: {exc}", flush=True)
                    errors[mid] = str(exc)
    return {
        "loaded": loaded,
        "errors": errors,
        "gpu_resident": list(_gpu_pool.keys()),
        "ram_cached": list(_ram_pool.keys()),
    }


@app.get("/v1/models")
def list_models() -> dict[str, Any]:
    now = int(time.time())
    return {
        "object": "list",
        "data": [
            {"id": mid, "object": "model", "created": now, "owned_by": "media-studio"}
            for mid in MODELS
        ],
    }


@app.post("/v1/chat/completions")
async def chat_completions(request: Request):
    body = await request.json()
    model_id = body.get("model") or "qwen-image-2.1-uncensored"
    if model_id not in MODELS:
        model_id = "qwen-image-2.1-uncensored"
    messages = body.get("messages") or []
    stream = bool(body.get("stream", False))
    prompt, ref_image = _extract_prompt_and_image(messages)

    cid = f"chatcmpl-{uuid.uuid4().hex[:12]}"
    now = int(time.time())

    def _chunk(delta: dict[str, Any], finish: Optional[str] = None) -> str:
        payload = {
            "id": cid,
            "object": "chat.completion.chunk",
            "created": now,
            "model": model_id,
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
        }
        return f"data: {json.dumps(payload, ensure_ascii=False)}\n\n"

    if _is_openwebui_meta_task(prompt) or not prompt or prompt.strip().lower() in ("/status", "/loras", "/help"):
        if _is_openwebui_meta_task(prompt):
            reply = '{"title": "Media Studio"}'
        else:
            reply = _status_markdown()
        if not stream:
            return JSONResponse(
                {
                    "id": cid,
                    "object": "chat.completion",
                    "created": now,
                    "model": model_id,
                    "choices": [{"index": 0, "message": {"role": "assistant", "content": reply}, "finish_reason": "stop"}],
                }
            )

        async def _quick_sse():
            yield _chunk({"role": "assistant", "content": reply})
            yield _chunk({}, "stop")
            yield "data: [DONE]\n\n"

        return StreamingResponse(_quick_sse(), media_type="text/event-stream")

    if not stream:
        try:
            reply = await asyncio.to_thread(run_generation, model_id, prompt, ref_image, None)
        except Exception as exc:
            reply = f"生成失败：`{type(exc).__name__}: {exc}`"
        return JSONResponse(
            {
                "id": cid,
                "object": "chat.completion",
                "created": now,
                "model": model_id,
                "choices": [{"index": 0, "message": {"role": "assistant", "content": reply}, "finish_reason": "stop"}],
            }
        )

    ev_q: queue.Queue[tuple[str, str]] = queue.Queue()

    def _worker() -> None:
        try:
            res = run_generation(model_id, prompt, ref_image, emit=lambda m: ev_q.put(("progress", m)))
            ev_q.put(("done", res))
        except Exception as exc:
            ev_q.put(("done", f"生成失败：`{type(exc).__name__}: {exc}`"))

    threading.Thread(target=_worker, daemon=True).start()

    async def _sse():
        t_start = time.time()
        last_ping = t_start
        yield _chunk({"role": "assistant", "content": f"<think>\n🚀 已收到请求，目标模型：`{model_id}`\n"})
        while True:
            try:
                kind_ev, text = ev_q.get_nowait()
            except queue.Empty:
                if time.time() - last_ping >= 10.0:
                    last_ping = time.time()
                    yield _chunk({"content": f"⏳ 处理中（已耗时 {int(last_ping - t_start)}s）...\n"})
                await asyncio.sleep(0.15)
                continue
            if kind_ev == "progress":
                last_ping = time.time()
                yield _chunk({"content": f"{text}\n"})
            elif kind_ev == "done":
                yield _chunk({"content": f"</think>\n\n{text}"})
                yield _chunk({}, "stop")
                yield "data: [DONE]\n\n"
                break

    return StreamingResponse(_sse(), media_type="text/event-stream")


@app.post("/v1/images/generations")
async def images_generations(request: Request):
    body = await request.json()
    prompt = str(body.get("prompt", "")).strip()
    model_id = body.get("model") or "qwen-image-2.1-uncensored"
    if model_id not in MODELS or MODELS[model_id]["kind"] != "t2i":
        model_id = "qwen-image-2.1-uncensored"
    if not prompt:
        raise HTTPException(status_code=400, detail="prompt is required")
    md = run_generation(model_id, prompt, None)
    m = re.search(r"data:image/png;base64,([A-Za-z0-9+/=]+)", md)
    if not m:
        raise HTTPException(status_code=500, detail=md)
    return {"created": int(time.time()), "data": [{"b64_json": m.group(1)}]}
'''


def _kill_matching_procs(needle: str) -> None:
    my_pid = os.getpid()
    try:
        out = subprocess.check_output(["ps", "-eo", "pid,args"], text=True)
    except Exception:
        return
    killed = False
    for line in out.splitlines():
        if needle in line:
            parts = line.strip().split(None, 1)
            if not parts:
                continue
            try:
                pid = int(parts[0])
            except ValueError:
                continue
            if pid != my_pid:
                try:
                    os.kill(pid, signal.SIGTERM)
                    killed = True
                except OSError:
                    pass
    if killed:
        time.sleep(2.0)


def start_gateway() -> subprocess.Popen:
    _kill_matching_procs("uvicorn media_server:app")
    server_py = MEDIA_ROOT / "media_server.py"
    server_py.write_text(MEDIA_SERVER_CODE, encoding="utf-8")
    env = os.environ.copy()
    env["MEDIA_DEFAULT_AR"] = DEFAULT_AR
    env["MEDIA_OUT_DIR"] = str(MEDIA_OUT)
    env["MEDIA_LORA_DIR"] = str(LORA_DIR)
    env["HF_HUB_ENABLE_HF_TRANSFER"] = "1"
    if HF_TOKEN:
        env["HF_TOKEN"] = HF_TOKEN
    log_path = RUN_DIR / "media-gateway.log"
    log_fh = log_path.open("ab")
    proc = subprocess.Popen(
        [
            sys.executable,
            "-m",
            "uvicorn",
            "media_server:app",
            "--app-dir",
            str(MEDIA_ROOT),
            "--host",
            API_HOST,
            "--port",
            str(API_PORT),
            "--log-level",
            "info",
        ],
        env=env,
        stdout=log_fh,
        stderr=subprocess.STDOUT,
        start_new_session=True,
    )
    _child_procs.append(proc)
    return proc


def wait_http(url: str, timeout_s: float, proc: subprocess.Popen, label: str) -> None:
    import requests

    deadline = time.time() + timeout_s
    while time.time() < deadline:
        touch_heartbeat()
        if proc.poll() is not None:
            raise RuntimeError(f"{label} exited early with code {proc.returncode}")
        try:
            r = requests.get(url, timeout=3)
            if r.ok:
                return
        except Exception:
            pass
        time.sleep(2.0)
    raise RuntimeError(f"{label} did not become ready within {int(timeout_s)}s")


def start_openwebui(api_key: str, email: str, password: str) -> subprocess.Popen:
    _kill_matching_procs("open-webui serve")
    data_dir = OW_ROOT / "data-media"
    data_dir.mkdir(parents=True, exist_ok=True)
    # Remove stale DB if password was freshly auto-generated so WEBUI_ADMIN_* always takes effect.
    db_file = data_dir / "webui.db"
    if db_file.is_file():
        try:
            db_file.unlink()
        except OSError:
            pass
    env = os.environ.copy()
    env.update(
        {
            "DATA_DIR": str(data_dir),
            "WEBUI_SECRET_KEY": secrets.token_urlsafe(32),
            "WEBUI_ADMIN_EMAIL": email,
            "WEBUI_ADMIN_PASSWORD": password,
            "WEBUI_ADMIN_NAME": "Admin",
            "ENABLE_SIGNUP": "false",
            "ENABLE_PERSISTENT_CONFIG": "false",
            "ENABLE_OLLAMA_API": "false",
            "ENABLE_OPENAI_API": "true",
            "OPENAI_API_BASE_URL": f"http://{API_HOST}:{API_PORT}/v1",
            "OPENAI_API_KEY": api_key,
            "OPENAI_API_BASE_URLS": f"http://{API_HOST}:{API_PORT}/v1",
            "OPENAI_API_KEYS": api_key,
            "ENABLE_IMAGE_GENERATION": "true",
            "IMAGE_GENERATION_ENGINE": "openai",
            "IMAGES_OPENAI_API_BASE_URL": f"http://{API_HOST}:{API_PORT}/v1",
            "IMAGES_OPENAI_API_KEY": api_key,
            "ENABLE_TITLE_GENERATION": "false",
            "ENABLE_TAGS_GENERATION": "false",
            "ENABLE_FOLLOW_UP_GENERATION": "false",
            "SCARF_NO_ANALYTICS": "true",
            "DO_NOT_TRACK": "true",
            "ANONYMIZED_TELEMETRY": "false",
            "PORT": str(OW_PORT),
            "HOST": OW_HOST,
        }
    )
    log_path = RUN_DIR / "open-webui.log"
    log_fh = log_path.open("ab")
    proc = subprocess.Popen(
        [
            str(OW_ENV / "bin" / "open-webui"),
            "serve",
            "--host",
            OW_HOST,
            "--port",
            str(OW_PORT),
        ],
        env=env,
        cwd=str(OW_ROOT),
        stdout=log_fh,
        stderr=subprocess.STDOUT,
        start_new_session=True,
    )
    _child_procs.append(proc)
    return proc


def ensure_admin_account(email: str, password: str) -> None:
    import requests

    base = f"http://{OW_HOST}:{OW_PORT}"
    try:
        r = requests.post(
            f"{base}/api/v1/auths/signup",
            json={"name": "Rick", "email": email, "password": password},
            timeout=10,
        )
        if r.ok:
            log_step(f"Created Open WebUI admin account: {email}")
            return
    except Exception:
        pass
    try:
        r = requests.post(
            f"{base}/api/v1/auths/signin",
            json={"email": email, "password": password},
            timeout=10,
        )
        if r.ok:
            log_step(f"Verified existing Open WebUI account: {email}")
    except Exception:
        pass


def main() -> None:
    signal.signal(signal.SIGTERM, _on_sigterm)
    signal.signal(signal.SIGINT, _on_sigterm)
    RUN_DIR.mkdir(parents=True, exist_ok=True)
    touch_heartbeat()

    gpu = query_gpu()
    log_step(f"GPU: {gpu['name']} ({gpu['vram_total_mb']:.0f} MiB)")

    installed_loras: list[str] = []
    try:
        write_status("starting", "setup", "Installing diffusers, LoRA & Open WebUI...", 0.15)
        ensure_media_packages()
        if EXTRA_LORAS_RAW:
            write_status("starting", "setup", "Downloading extra Hugging Face LoRAs...", 0.45)
            installed_loras = download_extra_loras()
        write_status("starting", "setup", "Installing Open WebUI...", 0.7)
        ensure_openwebui_installed()
    except Exception as exc:
        fail("setup", f"Dependency install failed: {exc}")

    preloaded: list[str] = []
    try:
        write_status("starting", "gateway", "Starting multi-model GPU resident gateway...", 0.2)
        gw_proc = start_gateway()
        wait_http(f"http://{API_HOST}:{API_PORT}/health", 120.0, gw_proc, "media-gateway")
        to_preload = BUNDLE_MODELS.get(PRELOAD_BUNDLE, [])
        if to_preload:
            write_status(
                "starting",
                "gateway",
                f"Preloading multi-model bundle ({', '.join(to_preload)}) into GPU...",
                0.55,
            )
            import requests

            r = requests.post(
                f"http://{API_HOST}:{API_PORT}/internal/preload",
                json={"models": to_preload},
                timeout=1800,
            )
            if r.ok:
                preloaded = r.json().get("gpu_resident", [])
    except Exception as exc:
        fail("gateway", f"Media gateway failed: {exc}")

    password = ADMIN_PASSWORD or secrets.token_urlsafe(18)
    api_key = "sk-media-studio-local"
    try:
        write_status("starting", "server", "Starting Open WebUI...", 0.3)
        ow_proc = start_openwebui(api_key, ADMIN_EMAIL, password)
        wait_http(f"http://{OW_HOST}:{OW_PORT}/health", 180.0, ow_proc, "open-webui")
    except Exception as exc:
        fail("server", f"Open WebUI failed: {exc}")

    gpu_now = query_gpu()
    outputs = {
        "login_email": ADMIN_EMAIL,
        "login_password": password,
        "preload_bundle": PRELOAD_BUNDLE,
        "gpu_resident": ", ".join(preloaded) if preloaded else "on-demand (multi-model LRU pool)",
        "installed_loras": ", ".join(installed_loras) if installed_loras else "default (chatrlabs-omni-turbo-8step)",
        "chat_commands": "/status | --last | --lora <name> --lora-scale 0.8 | --ar 9:16 --steps 20 --frames 49",
        "gpu": gpu_now["name"],
        "vram_used_mib": int(gpu_now["vram_used_mb"]),
        "vram_total_mib": int(gpu_now["vram_total_mb"]),
    }
    write_status("ready", "server", "Open WebUI Multi-Model Media Studio is ready.", 1.0, outputs=outputs)
    log_step(f"READY: Open WebUI on :{OW_PORT} -> Media Gateway on :{API_PORT}")

    while not _stop_event.wait(15.0):
        touch_heartbeat()
        if gw_proc.poll() is not None:
            fail("server", f"media-gateway exited unexpectedly (code {gw_proc.returncode})")
        if ow_proc.poll() is not None:
            fail("server", f"open-webui exited unexpectedly (code {ow_proc.returncode})")


if __name__ == "__main__":
    main()
