#!/usr/bin/env python3
"""Conversational Uncensored Image & Video Studio (Open WebUI) worker for Colab Playground.

Exposes 8 uncensored open-weight image/edit/video diffusers models as OpenAI-compatible
chat models behind Open WebUI 0.12.3 so the user can generate images, edit uploaded
photos, and generate MP4 videos directly in chat without ComfyUI.
"""

from __future__ import annotations

import json
import os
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

PRELOAD_RAW = (E("PLUGIN_INPUT_PRELOAD_MODEL", "none") or "none").strip()
PRELOAD_MODEL = PRELOAD_RAW.split(" ", 1)[0].strip()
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
OPENWEBUI_VERSION = "0.12.3"

API_HOST = "127.0.0.1"
OW_HOST = "127.0.0.1"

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
    ok_file = MEDIA_ROOT / "deps.ok"
    if ok_file.is_file():
        log_step("Reusing installed diffusers & gateway dependencies.")
        return

    pkgs = [
        "git+https://github.com/huggingface/diffusers.git",
        "transformers>=4.49.0",
        "accelerate>=1.2.0",
        "safetensors",
        "peft",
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
    uv = shutil.which("uv")
    log_step("Installing latest diffusers (main) & FastAPI media gateway packages...")
    if uv:
        subprocess.run([uv, "pip", "install", "--system", "-q", *pkgs], check=True)
    else:
        subprocess.run([sys.executable, "-m", "pip", "install", "-q", *pkgs], check=True)
    ok_file.write_text("ok\n", encoding="utf-8")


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
"""OpenAI-compatible Conversational Uncensored Image & Video Gateway."""

from __future__ import annotations

import base64
import gc
import io
import json
import os
import re
import subprocess
import tempfile
import threading
import time
import uuid
from pathlib import Path
from typing import Any, Optional

import torch
from fastapi import FastAPI, HTTPException, Request
from fastapi.responses import JSONResponse, StreamingResponse
from PIL import Image

os.environ.setdefault("HF_HUB_ENABLE_HF_TRANSFER", "1")
HF_TOKEN = os.environ.get("HF_TOKEN") or None
DEFAULT_AR = os.environ.get("MEDIA_DEFAULT_AR", "3:4")
OUT_DIR = Path(os.environ.get("MEDIA_OUT_DIR", "/content/media-studio/outputs"))
OUT_DIR.mkdir(parents=True, exist_ok=True)

AR_IMAGE = {
    "1:1": (1024, 1024),
    "3:4": (896, 1152),
    "4:3": (1152, 896),
    "9:16": (768, 1344),
    "16:9": (1344, 768),
}

AR_VIDEO = {
    "1:1": (512, 512),
    "3:4": (480, 640),
    "4:3": (640, 480),
    "9:16": (480, 832),
    "16:9": (832, 480),
}

MODELS: dict[str, dict[str, Any]] = {
    "z-image-turbo": {
        "repo": "Tongyi-MAI/Z-Image-Turbo",
        "kind": "t2i",
        "steps": 9,
        "guidance": 0.0,
        "desc": "Z-Image-Turbo (极速8步中英文文生图)",
    },
    "qwen-image-2.1-uncensored": {
        "repo": "Qwen/Qwen-Image-2.1",
        "lora_repo": "chatrlabs/Qwen-Image-2.1-Uncensored-Omni-LoRA-v0.1",
        "lora_weight": "chatrlabs-omni-turbo-8step-fp32.safetensors",
        "kind": "t2i",
        "steps": 8,
        "guidance": 3.5,
        "desc": "Qwen-Image-2.1 + Uncensored 8-step LoRA",
    },
    "qwen-image-edit-2511": {
        "repo": "Qwen/Qwen-Image-Edit-2511",
        "kind": "i2i",
        "steps": 24,
        "guidance": 4.0,
        "desc": "Qwen-Image-Edit-2511 (上传图片对话修图)",
    },
    "sdxl-nsfw-uncensored": {
        "repo": "Heartsync/NSFW-Uncensored",
        "kind": "t2i",
        "steps": 24,
        "guidance": 6.5,
        "desc": "SDXL NSFW Uncensored (极速无审查文生图)",
    },
    "wan2.2-ti2v-5b": {
        "repo": "Wan-AI/Wan2.2-TI2V-5B-Diffusers",
        "kind": "ti2v",
        "steps": 28,
        "guidance": 5.0,
        "frames": 49,
        "fps": 16,
        "desc": "Wan2.2-TI2V-5B (文生视频 / 传图生视频)",
    },
    "wan2.1-t2v-1.3b": {
        "repo": "Wan-AI/Wan2.1-T2V-1.3B-Diffusers",
        "kind": "t2v",
        "steps": 28,
        "guidance": 5.0,
        "frames": 49,
        "fps": 16,
        "desc": "Wan2.1-T2V-1.3B (轻量高速文生视频)",
    },
    "wan2.2-t2v-a14b": {
        "repo": "Wan-AI/Wan2.2-T2V-A14B-Diffusers",
        "kind": "t2v",
        "steps": 28,
        "guidance": 4.0,
        "frames": 49,
        "fps": 16,
        "desc": "Wan2.2-T2V-A14B (14B MoE 旗舰文生视频 [G4 96GB])",
    },
    "wan2.2-i2v-a14b": {
        "repo": "Wan-AI/Wan2.2-I2V-A14B-Diffusers",
        "kind": "i2v",
        "steps": 28,
        "guidance": 4.0,
        "frames": 49,
        "fps": 16,
        "desc": "Wan2.2-I2V-A14B (14B MoE 旗舰图生视频 [G4 96GB])",
    },
}

_lock = threading.Lock()
_active_id: Optional[str] = None
_active_pipe: Any = None
_busy = False

app = FastAPI(title="Uncensored Media Studio Gateway")


def _vram_gb() -> float:
    if not torch.cuda.is_available():
        return 0.0
    try:
        return torch.cuda.get_device_properties(0).total_memory / (1024**3)
    except Exception:
        return 24.0


def _unload_pipe() -> None:
    global _active_id, _active_pipe
    if _active_pipe is not None:
        try:
            _active_pipe.to("cpu")
        except Exception:
            pass
        _active_pipe = None
        _active_id = None
        gc.collect()
        if torch.cuda.is_available():
            torch.cuda.empty_cache()


def load_pipeline(model_id: str) -> Any:
    global _active_id, _active_pipe
    if model_id not in MODELS:
        raise ValueError(f"Unknown model: {model_id}")
    if _active_id == model_id and _active_pipe is not None:
        return _active_pipe

    _unload_pipe()
    cfg = MODELS[model_id]
    repo = cfg["repo"]
    vram = _vram_gb()
    dtype = torch.bfloat16 if torch.cuda.is_available() and torch.cuda.is_bf16_supported() else torch.float16
    print(f"[media-gateway] Loading {model_id} ({repo}) on GPU ({vram:.1f} GB VRAM)...", flush=True)

    from diffusers import DiffusionPipeline

    kwargs: dict[str, Any] = {"torch_dtype": dtype}
    if HF_TOKEN:
        kwargs["token"] = HF_TOKEN
    if model_id == "sdxl-nsfw-uncensored":
        kwargs["safety_checker"] = None
        kwargs["requires_safety_checker"] = False

    pipe = DiffusionPipeline.from_pretrained(repo, **kwargs)
    if hasattr(pipe, "safety_checker"):
        pipe.safety_checker = None

    if cfg.get("lora_repo"):
        try:
            pipe.load_lora_weights(
                cfg["lora_repo"],
                weight_name=cfg["lora_weight"],
                token=HF_TOKEN,
            )
            print(f"[media-gateway] Loaded uncensored LoRA {cfg['lora_weight']}", flush=True)
        except Exception as exc:
            print(f"[media-gateway] Warning: LoRA load failed ({exc}), using base weights.", flush=True)

    if torch.cuda.is_available():
        if vram >= 70.0 and model_id not in ("wan2.2-t2v-a14b", "wan2.2-i2v-a14b"):
            pipe.to("cuda")
        else:
            try:
                pipe.enable_model_cpu_offload()
            except Exception:
                pipe.to("cuda")
        if hasattr(pipe, "vae") and hasattr(pipe.vae, "enable_tiling"):
            try:
                pipe.vae.enable_tiling()
            except Exception:
                pass

    _active_id = model_id
    _active_pipe = pipe
    print(f"[media-gateway] Ready: {model_id}", flush=True)
    return pipe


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

    text = raw_prompt
    for flag, pattern in [
        ("ar", r"--ar\s+([0-9]+:[0-9]+)"),
        ("steps", r"--steps\s+(\d+)"),
        ("guidance", r"--guidance\s+([0-9.]+)"),
        ("frames", r"--frames\s+(\d+)"),
        ("seed", r"--seed\s+(\d+)"),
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
                frames = max(17, min(97, int(val)))
            elif flag == "seed":
                seed = int(val)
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
                    "22",
                    str(out_mp4),
                ],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            if res.returncode == 0 and out_mp4.is_file():
                return out_mp4.read_bytes()
        return raw_mp4.read_bytes()


def run_generation(model_id: str, prompt: str, ref_image: Optional[Image.Image]) -> str:
    global _busy
    cfg = MODELS[model_id]
    opts = _parse_directives(prompt, cfg)
    kind = cfg["kind"]

    if kind in ("i2i", "i2v") and ref_image is None:
        return (
            f"模型 `{model_id}` 需要一张参考图：请直接在 Open WebUI 聊天框里**上传或粘贴一张图片**，"
            f"再附上你的提示词发送即可。"
        )

    t0 = time.time()
    with _lock:
        _busy = True
        try:
            pipe = load_pipeline(model_id)
            gen_device = "cuda" if torch.cuda.is_available() else "cpu"
            generator = torch.Generator(device=gen_device).manual_seed(opts["seed"])

            if kind in ("t2i", "i2i"):
                w, h = AR_IMAGE.get(opts["ar"], (896, 1152))
                call_kwargs: dict[str, Any] = {
                    "prompt": opts["prompt"],
                    "num_inference_steps": opts["steps"],
                    "generator": generator,
                }
                if kind == "i2i" and ref_image is not None:
                    call_kwargs["image"] = ref_image
                else:
                    call_kwargs["width"] = w
                    call_kwargs["height"] = h
                if opts["guidance"] >= 0:
                    call_kwargs["guidance_scale"] = opts["guidance"]
                if opts["neg"]:
                    call_kwargs["negative_prompt"] = opts["neg"]

                try:
                    result = pipe(**call_kwargs)
                except TypeError:
                    call_kwargs.pop("negative_prompt", None)
                    result = pipe(**call_kwargs)

                img = result.images[0]
                fname = f"{int(time.time())}_{model_id}_{opts['seed']}.png"
                img.save(OUT_DIR / fname)
                buf = io.BytesIO()
                img.save(buf, format="PNG")
                b64 = base64.b64encode(buf.getvalue()).decode("ascii")
                dt = time.time() - t0
                return (
                    f"![generated](data:image/png;base64,{b64})\n\n"
                    f"**模型**: `{model_id}` | **尺寸**: `{img.width}x{img.height}` | "
                    f"**步数**: `{opts['steps']}` | **Seed**: `{opts['seed']}` | "
                    f"**耗时**: `{dt:.1f}s` | 已保存至 `/content/media-studio/outputs/{fname}`"
                )

            # Video generation (t2v / i2v / ti2v)
            w, h = AR_VIDEO.get(opts["ar"], (480, 832))
            call_kwargs = {
                "prompt": opts["prompt"],
                "num_inference_steps": opts["steps"],
                "guidance_scale": opts["guidance"],
                "num_frames": opts["frames"],
                "generator": generator,
            }
            if ref_image is not None and kind in ("i2v", "ti2v"):
                call_kwargs["image"] = ref_image.resize((w, h))
            else:
                call_kwargs["width"] = w
                call_kwargs["height"] = h
            if opts["neg"]:
                call_kwargs["negative_prompt"] = opts["neg"]

            try:
                result = pipe(**call_kwargs)
            except TypeError:
                call_kwargs.pop("negative_prompt", None)
                result = pipe(**call_kwargs)

            frames = result.frames[0]
            mp4_bytes = _encode_mp4_h264(frames, int(cfg.get("fps", 16)))
            fname = f"{int(time.time())}_{model_id}_{opts['seed']}.mp4"
            (OUT_DIR / fname).write_bytes(mp4_bytes)
            b64 = base64.b64encode(mp4_bytes).decode("ascii")
            dt = time.time() - t0
            return (
                f'<video controls autoplay loop playsinline style="max-width:100%;border-radius:12px;" '
                f'src="data:video/mp4;base64,{b64}"></video>\n\n'
                f"**模型**: `{model_id}` | **分辨率**: `{w}x{h}` | **帧数**: `{opts['frames']}` | "
                f"**Seed**: `{opts['seed']}` | **耗时**: `{dt:.1f}s` | 已保存至 `/content/media-studio/outputs/{fname}`"
            )
        finally:
            _busy = False


@app.get("/health")
def health() -> dict[str, Any]:
    return {"status": "ok", "active_model": _active_id, "busy": _busy}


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
    model_id = body.get("model") or "z-image-turbo"
    if model_id not in MODELS:
        model_id = "z-image-turbo"
    messages = body.get("messages") or []
    stream = bool(body.get("stream", False))
    prompt, ref_image = _extract_prompt_and_image(messages)

    if _is_openwebui_meta_task(prompt):
        reply = '{"title": "Media Generation"}'
    elif not prompt:
        reply = "请输入提示词（支持中文或英文），可选参数：`--ar 9:16 --steps 20 --seed 42 --frames 49`。"
    else:
        try:
            reply = run_generation(model_id, prompt, ref_image)
        except Exception as exc:
            reply = f"生成失败：`{type(exc).__name__}: {exc}`"

    cid = f"chatcmpl-{uuid.uuid4().hex[:12]}"
    now = int(time.time())
    if not stream:
        return JSONResponse(
            {
                "id": cid,
                "object": "chat.completion",
                "created": now,
                "model": model_id,
                "choices": [
                    {
                        "index": 0,
                        "message": {"role": "assistant", "content": reply},
                        "finish_reason": "stop",
                    }
                ],
            }
        )

    def _sse():
        chunk1 = {
            "id": cid,
            "object": "chat.completion.chunk",
            "created": now,
            "model": model_id,
            "choices": [{"index": 0, "delta": {"role": "assistant", "content": reply}, "finish_reason": None}],
        }
        chunk2 = {
            "id": cid,
            "object": "chat.completion.chunk",
            "created": now,
            "model": model_id,
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
        }
        yield f"data: {json.dumps(chunk1, ensure_ascii=False)}\n\n"
        yield f"data: {json.dumps(chunk2, ensure_ascii=False)}\n\n"
        yield "data: [DONE]\n\n"

    return StreamingResponse(_sse(), media_type="text/event-stream")


@app.post("/v1/images/generations")
async def images_generations(request: Request):
    body = await request.json()
    prompt = str(body.get("prompt", "")).strip()
    model_id = body.get("model") or "z-image-turbo"
    if model_id not in MODELS or MODELS[model_id]["kind"] not in ("t2i",):
        model_id = "z-image-turbo"
    if not prompt:
        raise HTTPException(status_code=400, detail="prompt is required")
    md = run_generation(model_id, prompt, None)
    m = re.search(r"data:image/png;base64,([A-Za-z0-9+/=]+)", md)
    if not m:
        raise HTTPException(status_code=500, detail=md)
    return {"created": int(time.time()), "data": [{"b64_json": m.group(1)}]}
'''


def start_gateway() -> subprocess.Popen:
    server_py = MEDIA_ROOT / "media_server.py"
    server_py.write_text(MEDIA_SERVER_CODE, encoding="utf-8")
    env = os.environ.copy()
    env["MEDIA_DEFAULT_AR"] = DEFAULT_AR
    env["MEDIA_OUT_DIR"] = str(MEDIA_OUT)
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


def start_openwebui(api_key: str) -> subprocess.Popen:
    data_dir = OW_ROOT / "data-media"
    data_dir.mkdir(parents=True, exist_ok=True)
    env = os.environ.copy()
    env.update(
        {
            "DATA_DIR": str(data_dir),
            "ENABLE_OLLAMA_API": "false",
            "ENABLE_OPENAI_API": "true",
            "OPENAI_API_BASE_URLS": f"http://{API_HOST}:{API_PORT}/v1",
            "OPENAI_API_KEYS": api_key,
            "ENABLE_IMAGE_GENERATION": "true",
            "IMAGE_GENERATION_ENGINE": "openai",
            "IMAGES_OPENAI_API_BASE_URL": f"http://{API_HOST}:{API_PORT}/v1",
            "IMAGES_OPENAI_API_KEY": api_key,
            "ENABLE_SIGNUP": "true",
            "WEBUI_AUTH": "true",
            "DEFAULT_USER_ROLE": "user",
            "ENABLE_TITLE_GENERATION": "false",
            "ENABLE_TAGS_GENERATION": "false",
            "ENABLE_FOLLOW_UP_GENERATION": "false",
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

    try:
        write_status("starting", "setup", "Installing diffusers & Open WebUI...", 0.15)
        ensure_media_packages()
        write_status("starting", "setup", "Installing Open WebUI...", 0.65)
        ensure_openwebui_installed()
    except Exception as exc:
        fail("setup", f"Dependency install failed: {exc}")

    try:
        write_status("starting", "gateway", "Starting conversational Image/Video gateway...", 0.2)
        gw_proc = start_gateway()
        wait_http(f"http://{API_HOST}:{API_PORT}/health", 120.0, gw_proc, "media-gateway")
        if PRELOAD_MODEL and PRELOAD_MODEL != "none":
            write_status(
                "starting",
                "gateway",
                f"Preloading {PRELOAD_MODEL} weights into GPU...",
                0.6,
            )
            import requests

            requests.post(
                f"http://{API_HOST}:{API_PORT}/v1/chat/completions",
                json={
                    "model": PRELOAD_MODEL,
                    "messages": [{"role": "user", "content": "a red apple on a wooden table --steps 4"}],
                    "stream": False,
                },
                timeout=900,
            )
    except Exception as exc:
        fail("gateway", f"Media gateway failed: {exc}")

    password = ADMIN_PASSWORD or secrets.token_urlsafe(18)
    api_key = "sk-media-studio-local"
    try:
        write_status("starting", "server", "Starting Open WebUI...", 0.3)
        ow_proc = start_openwebui(api_key)
        wait_http(f"http://{OW_HOST}:{OW_PORT}/health", 180.0, ow_proc, "open-webui")
        ensure_admin_account(ADMIN_EMAIL, password)
    except Exception as exc:
        fail("server", f"Open WebUI failed: {exc}")

    gpu_now = query_gpu()
    outputs = {
        "login_email": ADMIN_EMAIL,
        "login_password": password,
        "models_available": "8 (Z-Image-Turbo, Qwen-Image-2.1 Uncensored, Qwen-Image-Edit-2511, SDXL NSFW, Wan2.2-TI2V-5B, Wan2.1-T2V-1.3B, Wan2.2-T2V-A14B, Wan2.2-I2V-A14B)",
        "default_ar": DEFAULT_AR,
        "prompt_flags": "--ar 9:16 --steps 20 --seed 42 --frames 49 --neg ...",
        "gpu": gpu_now["name"],
        "vram_total_mib": int(gpu_now["vram_total_mb"]),
    }
    write_status("ready", "server", "Open WebUI Media Studio is ready.", 1.0, outputs=outputs)
    log_step(f"READY: Open WebUI on :{OW_PORT} -> Media Gateway on :{API_PORT}")

    while not _stop_event.wait(15.0):
        touch_heartbeat()
        if gw_proc.poll() is not None:
            fail("server", f"media-gateway exited unexpectedly (code {gw_proc.returncode})")
        if ow_proc.poll() is not None:
            fail("server", f"open-webui exited unexpectedly (code {ow_proc.returncode})")


if __name__ == "__main__":
    main()
