#!/usr/bin/env python3
"""ComfyUI Workflow Hub (Multi-Select: pixelaigc MiniMax-H3, Qwen-Image-2.1, Qwen->H3, Wan 2.2, LTX-2.3, Z-Image) worker."""

from __future__ import annotations

import base64
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import threading
import time
import urllib.request
import zlib
from pathlib import Path
from typing import Any, Optional
from urllib.parse import unquote, urlparse

E = os.environ.get
RUN_DIR = Path(E("PLUGIN_RUN_DIR", "/root/.colab-playground/runs/manual"))
STATUS_FILE = Path(E("PLUGIN_STATUS_FILE", str(RUN_DIR / "status.json")))
HEARTBEAT = E("PLUGIN_HEARTBEAT", "")

WF_PIXELAIGC_H3 = E("PLUGIN_INPUT_WF_PIXELAIGC_H3", "1") == "1"
WF_QWEN21 = E("PLUGIN_INPUT_WF_QWEN21", "1") == "1"
WF_QWEN_TO_H3 = E("PLUGIN_INPUT_WF_QWEN_TO_H3", "1") == "1"
WF_WAN22_I2V = E("PLUGIN_INPUT_WF_WAN22_I2V", "0") == "1"
WF_LTX23 = E("PLUGIN_INPUT_WF_LTX23", "0") == "1"
WF_ZIMAGE = E("PLUGIN_INPUT_WF_ZIMAGE", "0") == "1"

COMFY_PORT = int(float(E("PLUGIN_INPUT_PORT", "8188") or 8188))
BG_MODEL_SYNC = E("PLUGIN_INPUT_BACKGROUND_MODEL_SYNC", "0") == "1"
CF_TUNNEL = E("PLUGIN_INPUT_CLOUDFLARE_TUNNEL", "1") == "1"
EXTRA_LORAS = (E("PLUGIN_INPUT_EXTRA_LORAS", "") or "").strip()
HF_TOKEN = (E("PLUGIN_HF_TOKEN", "") or "").strip()

COMFY_DIR = Path("/content/ComfyUI")
WF_DIR = COMFY_DIR / "user" / "default" / "workflows"
MODELS_DIR = COMFY_DIR / "models"

COMFY_TPL_BASE = "https://raw.githubusercontent.com/Comfy-Org/workflow_templates/main/templates/"

PIXELAIGC_H3_Z64 = "eNrtXG2T3MZx/iuodSXh0Ys9zAxeryofTiRFXokvCo+ioyJZq1lg9g4iFlgB2DueJVXRkkuK7ciyE8mxbNmSHcV6cUWWX2TJEi3/F4d7R36Kf0J6BtjFAAvcYkm5kg9RUeQCM9M90/1Md89MD57t+F5no2NajJrI0FVtwAxVx56jOkPHUF0d2ZY3oM6AoE63E7M9P/GjsLOhdTsBTdJ+GHmsz0kgjPNXgR/eFK8wcbodXiHpbFx7tpPVgobpwZgBz/MR9bZGdIcB4XHE66hId6yerRNL0zTb0JFpdXVb13oY6cQmjqFbtnOj20n8rwOBa9jSugTp8GIY0B0g8Ozz3U4UeyzubJBuZwScRUf9cDxJsz4EkUsDaO31QzrinZj++Ivpi69CD/JnP+9Q3sdTly48cgke931vh6XAoVwP+PHRdjbCSRA8362hf//2tw6/8/7hD16++/nv73767bt33i54TcYBiKBgtnVh8+yZJx4/f2nzdB3LvHqZJww+mqTtxyd4VFh2MoqcAib6jfpxfOPDoz++X9C5sLn9WEEmf8qpzDo2jqMxi1Of6//ZzkVQh8JbK8MoVrb/9nIJAs/PBpz092gwEZDpnHt8NDl4dH/w5Obm+Z0LTu/poT8ENpnsRT8zTKFjMWVoqEcQtk3DQIalWbhrYE3v6QhbxECORrQSphCUEN0A2GmmbWpWl2CzFmL6/0PswSBm/B+DmL65PfiHzc2rsX26CWKaMe+I7oLNGRKkMtejqj7QbJUyx1aHlA4oGgxNRIYS+pCtCRtWQEy3tB4HmG07xAJwka7pYHijE2TrWDPgVy3ejHq85dICSYzGaSGv7SuXty6erVNyXnMBWHlxGPkJ6yeMybC5eKWOklS1idokZGmm4OWAL+o2UXMDf9yWWlG3idoeZW2JzasuTkc6YAHUoBPPjwBYrADwrFEfrcABKjf1N4hi2rbDRd0maknKxslSFWe1GkftTWKa8oBAGjRMLXnEj4KxuVI/4qxmUwdpMmZu2hcMWoy4VL2J5ojt0LF/iwVJiw5KlZvoDf0YIp5hnCkl2aWcolVr+3g8pMvapKu0NJaa4atbp89cKvQwe8zpzR5nVhg54OgXDOiYB3hs/8wtsF6TWFjIG7Vmc/rJe9N33j360TcPP/7k8PYHR6+9d+/dX9x7918Ov/3te//0h8Pv3j760+f/feefeenHH0xf+s305c/vv/7m9J3f/dftF6Y/+OToJ7env3n/8OOXgEJG6vC3H01/8ou7dz6dvvzZ3U9vT1/94N43f3Tv0/en3/s+lE7f/Aio3f3ss6Nffz596cf3f/jWvZ//Ekrv//tPgWCnayId2w44cwtCRAJSHPkhmPBb/V3SHwZ4j/bHMVgXr++Hqd13o3AvjtJeQocsZWESxRwNz+yzkOwFfYIHfal5uDcc6326/0ylulRlz/eYmPr94RiZzfXmJgLqEdxcL53Eg6iv86nXZyPad2+OU9vQyg3srtntIHPDUU58DfgnbsxYuNbpaj197rYcXLgDuseu8n4Wrsm0EcTaOjEspCEDIZP7KdKDuNuGWAnkiPXCaRHH7BmOZVuOibFpGV0IpXoQUemWYxEI1LPKi07LbBkk3Xv3pfs//75kRvK+1sAX3LGj10YQWQw0/d4r02+9cnTndkFt6AdMGFcA+NC/1cZLVpssj8MO374zvSPFQRCDjGjawnLlFZdzOLrzg6O3vzF9472CiQvCdUs8Hn2yf/rJi5sXtk4Jhv2rpNY7inarBXoznSxXUVOEVmtLBJ31C4D/C4D/c6S/6wAZOkmj2T9FHIYKC3mBxje9aD+8GKVStI9tG5aLxMC2ZtuWYVjHgVrXta4lQrNF4KI64JYkBA+pnwa8L7wPG8oFqB8o58X42wz8K1+Rm1wPr4cnT4J1OHmS/1SVa61MzI0Tu2k6TjbW13cnOzt+uDOkLuu50fqpaDQ8UC/FOzPRqufIOtj0KNhj6yPqh+tAbr0Vj7Vqd5ot2ZfXnWYea5moPH84nPDdiD5XVJDUya2V8X+IPlf7sL4q73wsKbuV9lnIZ2VcDGQVl/QQgygxX1+Fqej99XAO5O0Uws4dppwH08HDQl741FNPXQ//8ta/vqCInjyxtX49/PNrb/75tdvwRxEFuez4+xcURamUclwUReUKreBbbfzaYuNmsDV0akHxLZi0AkRB5zWZX1lHs0pKqeIqmsv1InR3mY2jOFW2kmTC+KvMmj0eMJowZTL2aMpmulNEwKucuLYzAXEXmPMiNwGwQZ1eBEjzwySlQSAwsJ5R6IvSib+2ptDQU8CrjmnMlJg9M/Fj5uUY6CmnWXIzjcbrp4Jo4uXcE1jPB0G0rwDVQcAbib4lXSWJ4A+s90N/ZzcNDtRkMuZjmdNTRvRACaNUGTCF7lE/EO0PWNrLptgpGvJSUImyzv9OfSDG4hgktKFcmwHW55KRZtiOn+5OBny862JUNIzCg1E0SdbLLYTdBKGtK8M4CkHynpIVFLT7s5LjmBRTuKGVYPS1KL455FKa89jP3/RTNhoHXJDtuDS2Az4dcHtuBMtLcHtfwRiDpxvszF9omtYpnLW5zFnraAVnbTQ7a+0BnHVmDJVzpLWvnrfg2LlWPBbS3N/f7+Uzr+dH64Mg2pl5BHWXrIFmZlT+LlF2WMhiGqjjSQzyYF0lGoW+CuOgQV7Gp08G5J6ylSpPR2A0ggNlEnIjkMI0SoRd6Cpiu6qrCBPYFfNLGLTsZ04LZpEoV/ZB5crJkyGQ32MwpVgML0X9kyc3lL3IdxmfWMBFYcMhrKmTjM4I7J2r8EkrugRzbNYhP1SokoDPCcTO2z6NYYLTBNrxyRXQA8ZnOIyFDoEbL+4pl4RquEQmYyWNFPyYIpzShA+6q2B9OM75ZuV0AMpUkKEkDKyml/Ry4zUzTEEWQ6nzmfUVZGDAT6v5tD6GaHVdNMhinb+89c6/KXWecyU3u5b3cVP0Pd2Fwc6mVub2H2NceByiM59/8mS2PcdVIVZ1PliudBf0tBtxRbgQe8cUNLDHcvHwQurCsMY0PIAOZapUTng+BfhNQJfbj/5jN9PeGldVFDIFkOnezPgB1gEP68ou4zaU801YClCh4Bdm+lC2Qd8uOPcewB2gm2PHpeEeTbgOqWKZ9vgW7yV4EuZxNLp0PAa105SX3UJE15VsN6WrxBxdUMb1Cj0LUn8M0ImGCsFZp2b7SsqJXN1rvGPcXTJh3UVDmJ2+p4gtFOUpWK3tpLtPKYMDIZELFAZ15ha4mYR7aYUfQwGqQ+gTl1GGKV5RYBmGhCxVUFLBEKhCPMoJZN38qrGm7MS+GIbA5GoW0F5iAZFD9J5tYQRralvHWMNgAmGpr4FJxPCaOBaSFuGa0YNXtg4tHMu0dL1rEQPaE1M3TUPDBJNa+4hXt4/bwBLUnqYgrgSgMIQ5HLqslbF8Tim2zpTnlE2xMwc/8jl/Yqbxvyd4TXnuevicqqrz/+FRAa8A1cXuxnOKqdnKLQW8hJKXkaIMRg5lOjJnZXpRZps6L7O1WZlRlDmmBmUGQDIvM4sypBmcKGebF1pSIRgJXqjPqdpSIUaipTXvqiMX2pwn7/GsUG7Kp8ctPlOyUtTT5ELLLBdK4kGGxlvaBM8KpXEiUwjBwfOWMk8b80Kk4VwMuMTUwZootUXbFqi/UWwv8v3FLj810boOhr/y3YEbXX7C2OWnwJooRrDMzrY6RRG8wGhWhOdFQHgHTMY4B6rHhmBiuXkQm5bJZLAT0/Fuccrc9owGjEl2mg29AH8KE3PjWbEve5Zz2/LEGR9/5gdLW/IhN1+xb82OuPmLywyapKKS9nzloBzM1tDfySbL7IyMO2xugsSenHKiCCbWOvkUvSgmbDYgFQGZATeaMBtF5GSYWle3QI4Aqy7RbL5Nm83mUjtcbmdavJWdtTJFI2lTTojOs4iGXWpBcMY8VdddXbWp66iAW0PXPDqwhoNiD6jx1CkQAsp2mq0bUsRnmNADvdij7DhDsF/6wFVdPCCqTgaa6iDEVGY7MEhmDyzLKhg2n04VHLG2yNGUOVLTwzZCqmkRV9UtpqmUOrrqedRybWJixHTpCLX5BEtiidECS1tiaSFNo5ZtqYZBTFXXNKzaujZQkYeHnsY3YDUqbeo1H3PJLBdGaWsSS0/XTALUVaZRBnJFjjqwDU/lW7beQPdMhtDiWdXxHMkCRyxxxA7YGQODSAdYA44OVW3LQqprmyZzkeOYzGx3Oibz5EuAukO2cj9kRA2RjRwXFDoYIoDwEH7ZJjVVh2kWQUPX1AxJ2MecqkndIHhh6DKkGLVhgMRTNeKBsF0PuDlDrLom1TFhDPAhDb326E1mtihnGUxU15jBHMAR0SxVpzZTqT60VUQotjyYSo5HWhzIyRPGlIQsnemV+uDI6CIacm2baCpxHUfVPUNTbTLQVc1xbRcTy3KRdBJ6/FGePHK7OnJHRhhyGCPGYKhSx8OqbjpEpdbQUl2NDC1vYCEwGAXX4w77ZJ7OAk8ZTTBRKEWOoWJs8qmLTHVggWkcYA9ZlDCDuFg+aZAPBGsO82ZG0VhgKuNJIwPHMEyISXWuZ2w5KijVVh3b8TyiD6ltS0xLR4nH8DQXeNrZKaC87Z9BzBtgEyFXZaB2mEIuTGUNugMitkHheGi7bquzxpy1yfXaeGSZ9cmEkCEzYTfmQWXm8Cs5ZEW6z9XNMzy/A0LcYmAa+DzdsaSEC5Nv82sPlcMDJmf6vVeO3v2ojcVskT0ApnT5ge7mGUnEm1JKTfYwi7XsLnK0G+2yYWSBZTtkcg5J2zPNScztxF//3AFYeX4sFp4HmRghyKxdcbQjN59fWF8KIQM8tgQhoxFCSPtfw5D+pWEIPPuXDKBjD7u/XAAdy2p1AB1DrgAQkQV5mvF9+U3erkCRwfO+bAlDmGhdU8YQX08FdJxALLsxpEHCClA5LTF1HhYtYSpFFnQE62rJ353fvHJmHl5wzJi1J8vVvKU6nPBRLwXc/bd+WzrH33zi9JbkGmaP8zQU02wPPFnMdUqU0vUWtVNWjGU+oGLIX00xxkMoxv6ykzSRaa2qlyUqKQ7uH9sWsoizPcVCL5bDHTeSFEOsRqvb1ujef/nlw7c/mb7xXtX0ZgqJ25rfUvXV0ibmXSiYb29eePz8mcvSunn+otBASwVUxFlr3cB69sWmG195SOkUupQfJIicmiRpNNr09mjoiiV2rhvCtxtsXJk0qOE4pm3Sz/SNDw5/+/PK4r4QysVLW9sFxnWtdoJM77w+/dWdknTF2WRc0Dn7BMSZl4vsIVyffryoplzpTWoCUvXW9N5//Onw7TtH3/2xRMrfGVFp+m9vnb2wuV0QsmsJZVakOncD8bZfySOvGBRkLzcKVSOVVW4gma3GjS64kIb87TdeAYVWaXpMaNXrLyPePqW7HqvHm5/CX586v/V4/aLBsiuLBoS1VTKxFyTCWVXtzkOmMGNs1aeG/frz6U+/U7ARpJdzEOXLE8/uffjF9J2XZaXu+W5t3mojp7zJaqaTC7Dgmj9JepTtpe20NJglACzGsCvmgT5kKPvguTeV2LZEqCnKfbAc147YcqfgPyTXUVyIuExDLxpdzG237MxNOcriLsSpn0/WSv7i/o9ePXzzs6N3X2mzK9zqzgLWrOUBVMVXzZxTja/iFPS2K3JZenU6Q91OLKpwKRaZvcUeyKmYgckt5/ZicTrgaOW7cgg1rGDRw9xkSjoNSesQQ9b7icoSgebrpgVbIi8WOLl6Zzv99N2j70q2aThuk9s/rL3VUKU98NO+x8bpbkFefrWYtV+PuaLNauavmhS9LKefn+i0M4ESZupAh/WuLa2mJPPODRo/Wy+O1qXDbAsWXgbRKpMetV1boabF1Wz3v9OtWyDxPvdoZcM7eyOjoAvK6T5y6dL5M5sXi2WXZsjXWQbHcBgscBjUQaCZV7N3/dl79774opQ7zmTxLs1Vl2qvBrDDjz88euEPBdvZdKnZLE+Oy3x//XeHr0sxTjYNFk43sk1o50bDNH5x+tFr09t3CjJcgAWdsjhXChjrUFu/C0RvnTDy9JQTVDmpYH1tTfmqcsJQVOVEfenfKMjK/5ET1QsD/Xjsj3yeL/NoENG0us1Ymi64ecGLWl83lUUohtb2LpbsEM0vGTvXYKYJ4zTLMhHCUE7MDpvWOm0UWRFlrekqdFCkHz5CE989O1sWyiGKXbVWZr347ZbSP3zvZ6U4XMSX0i3WS6fPnJf20+rXtIc/+dndz38vX/IIPZHvwE/xpVD74umtK1uXLhYn7nzZ1yKUWVwyz5fIdUtmMW9xS9cii/rYJVmhnScunrlSvyIzSWVF5qxwWaNm5E9cZGl1QfaQN1QxRg028aPDVz6sLsv2RZJd32u5PCtVX9G0V4A4Q14NELOVfdvlU0lbxx4BtL1595BLqIe+g1FZSVXptTgyaM2muoxyyiZq291l3iSoWilDI5VdUUS09ol+D2+m6iF+76MXp5/9orxjJg1g6ZbqvG6Lu3X/+R+lCOOBLi9jQo7ZuFrYsmrhNmc1V5ua27O9wNnzbC+wbm8w29tYxfhuy3JdhG3i890zfoEUSeFKAcR8mp0jV/g11PPR5U0pwsc26mnYdByHEIxM7Agb3dOQriHb1ohFDCljX9N7EO8V/5EuMpyeLb0x62+NorY7bDPctoIxdmrVLycAfTk37TGp32JO0lhkKcs4nr9ZhrV51eWzhV/d2IvpSB7Q/M1COF0zorzyX9fjEK0LlqUlsmtQucwot7pGjbpiESotdvXFmSCyNa9ElfvTCDukB+H7/D+Ruy19S0bHuIe6RAPIy7XqEd/WcvM94fJucu2WKI8EnYc4UUROfWhazm96kK8gIKf+pLOUxPQA30hATv3+0DxF9aE/lIKc+g0tcYNCivHyx+N9U1ZLMhn1vc9uZRTE58/HU8+rSeTrux5U7FFQsUYN5IOKJQIrv9Q8wKwRSzdJE8Wb5iVN5v+sG8ecjxUU52dKTQdY4KRWNTilyV9rc67SMb/0tMcUsbhVEvbMhN+VUIIourmhjIG3uKkzgAbKTkw9HzqtjGnA0pR1lavntpU0pu5NcXkHOgWhL7/qczZm7Ca/8phO+DUVeM/v/+zG/L4jNB5BI8YvAV0++0j2GhbSrkIHLM6W1F3grw59JWZpHCk0HUXJeJfFwHEURZ4S0JAflIqehRG/r7nju+JW1RV/xEBgbON6eE1LVJTcEH3kPQEGILgwEVdnxMTsip/ZwK9n3x94Yut6R+GXf2icZLfNeBeTceCn2d00JQk4PJXdKPa/HoXAWnnaB1nEwP4aSlTcM4DnOX6NzJ2kXWiQyWLM7QGLlcEkSRU3iBKmTsZdIWBxiy6QxJvcPOANRf4n5VeGkknIyXPaqg7kTwWMhtDl7Subl7kFgD67MYN1dpL3vQuFGYD4cKDffHgXr1y+dB5WQPCKUXeXX3jaDxV2C1QWHCgRaJ0z0ROVj+BRP4ShuXwc1zunty6fOXXlzGnlkSeVQky7UeCBDvmdrBIOdkBYnDxAJODPsKiIxPVXHwoOhJpm8kmgdQCDhbZhkl2L4MrlKf+Z9FOwm8rTk9FYXMhTxpNkV/XD7MHzE7GUyu7TidyajRw3e3NYJ27EYZPwy6VePBkpIxg6ACQjn0TDVBmI635iCMBNFWGxkp2fi2uCibhABbIH9LEg8g6UIRU95DOOI4irVkF5N4JAXGzkl9bE1V0XdBWDfAO24w8C6IoXiauFI+j9mEHtMyEILNkVQzrFuwbc3V0K0gS8JPP6MQPFpmKqg9Ri6Nkgg24mDDGSuUSyV5NBhu0BgLkH8QLhl65Mu2sR6QN0xXdWijtzsytzpT0NvWcSZOiGYVkmMvWuwT9OBy9s0zBNi9hI/kwY6ZmWQwzDIDbEFTq/ElP/JTokJ1xwRM4PxTfSeMKW7Bd++Mf7v/zh4a9ea5uu3fLLS5jU5zQcvfHF3U9fnr746tHv3m6Xq93qw0yY1Ic709uvlFaOs7tnS33cvOKKX8P78I+wKF4SDRQxcFMuxS9/WKJS7/YLMm2ztWrgWevS6j8s1CXZLuD8MlaO/2JX90K2Y1K5rKTxlDtDZGFrXVNscM9vjpGhZTtcG3NYz3MsC7Ii4yPb/JQJ2yinazor0CUF3VPljVWZNiI4J67bKxDXC+IiLU74dPAdrjhxU2bfzJE5ObNBWG34SJfsilRU8KM7ftifpTbnj2CvU2ESUhqDfvvzxNXsMSsuJdPPb67aJZr8MOMYmkhrRROGWCJqHE9UrxDVKmfthfUtkzVXI4uqe97y8YFM11qNLl5IGpsTLgvXWY0uqW4TFWQrStOqSEDHU9arYXNB2VpCudJns1HGpQC/kHSV/rHkHdSIjGxFWNAtq1CaKa3ookomQiEPp9xfsmR6NENZrNjndB1ttWmnt5p3yKwA7niy4s5oQ3ezjIOiv0aJsLqgOISW9Bg3qc4xl5HGS0iTRtLWEtLLxKxX9w4K0hVgaNbxU3CBdDmVZO4JNaMCjGXIsBpVmAVVBeVlcrbLlBFqTXmZmCuyMJpntSwKjJaQLePCbJ56Ipwt6JIldPWKIFoT1pcQNsoOWm9NuAIKfTUnrTWZe4zNVQgvRBTHEF4GCVLuMmktivK8WxICiMOOerrZJnVxy6dqkJ3VHF8zYbQS4fYdxkskbC4RBWoSMVk2P6xje4zrZzOpQA3jFW2x0UDXWkJ3mSE2G+jaS6TglOli3BbCxFlmLrUlpFHVEsNSgd1KY5qtG54vf4hiVtKZfUrs6uxjGB3U062e+DjA1XPb/ey2Qf5l4Dxnr6YkFp/P0LKSCyylHk1p9uH1fBOCFzzG2HgL2MUj5vmiRVbmZV/ygFUwJ9KzLBsAp2ENER0mITd0w2HCl+fX4K3Zw4ZNbMu2TGSBm+EXwbUeIaZOiGHrsHIzbsCCrPi8Byxdn/8fQtydkg=="
QWEN_TO_H3_Z64 = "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"

_status_lock = threading.Lock()
_stop_event = threading.Event()
_sync_busy = threading.Event()
_child_procs: list[subprocess.Popen] = []


def log_step(msg: str) -> None:
    stamp = time.strftime("%H:%M:%S")
    print(f"[comfyui-workflow-hub {stamp}] {msg}", flush=True)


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
        if any(p in parts[1] for p in patterns):
            try:
                os.kill(pid, signal.SIGTERM)
                killed.append(pid)
            except OSError:
                pass
    if killed:
        log_step(f"Stopped previous process(es): {killed}")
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


def _clone_custom_node(repo_url: str, folder_name: str) -> None:
    dest = COMFY_DIR / "custom_nodes" / folder_name
    if dest.is_dir():
        log_step(f"Custom node already present: {folder_name}")
    else:
        log_step(f"Cloning custom node {folder_name} from {repo_url} ...")
        subprocess.check_call(["git", "clone", "--depth", "1", repo_url, str(dest)])
    req = dest / "requirements.txt"
    if req.is_file():
        try:
            _install_pip_packages(["-r", str(req)])
        except Exception as exc:
            log_step(f"Warning: pip requirements for {folder_name} had an issue: {exc}")


def _ensure_comfyui_and_nodes() -> None:
    if not (COMFY_DIR / "main.py").is_file():
        log_step("Cloning ComfyUI ...")
        subprocess.check_call(
            ["git", "clone", "--depth", "1", "https://github.com/Comfy-Org/ComfyUI.git", str(COMFY_DIR)]
        )
    else:
        log_step("ComfyUI already present at /content/ComfyUI.")

    req = COMFY_DIR / "requirements.txt"
    base_pkgs = ["huggingface_hub>=0.28.0", "hf_transfer", "requests", "safetensors"]
    if req.is_file():
        _install_pip_packages(["-r", str(req), *base_pkgs])
    else:
        _install_pip_packages(base_pkgs)

    (COMFY_DIR / "custom_nodes").mkdir(parents=True, exist_ok=True)
    if WF_PIXELAIGC_H3:
        _clone_custom_node("https://github.com/Larryvrh/ComfyUI-MiniMax-H3-Turbo.git", "ComfyUI-MiniMax-H3-Turbo")
    if WF_LTX23:
        _clone_custom_node("https://github.com/Lightricks/ComfyUI-LTXVideo.git", "ComfyUI-LTXVideo")


def _fetch_template(filename: str, save_as: str) -> Optional[Path]:
    url = COMFY_TPL_BASE + filename
    dest = WF_DIR / save_as
    try:
        with urllib.request.urlopen(url, timeout=30) as resp:
            data = resp.read()
        dest.write_bytes(data)
        log_step(f"Installed official template: {save_as}")
        return dest
    except Exception as exc:
        log_step(f"Warning: failed fetching template {filename}: {exc}")
        return None


def _install_selected_workflows() -> list[Path]:
    WF_DIR.mkdir(parents=True, exist_ok=True)
    installed: list[Path] = []

    if WF_PIXELAIGC_H3:
        p = WF_DIR / "01_MiniMax-H3_FL2V-I2V-T2V_pixelaigc.json"
        p.write_text(zlib.decompress(base64.b64decode(PIXELAIGC_H3_Z64)).decode("utf-8"), encoding="utf-8")
        installed.append(p)
        log_step(f"Installed workflow: {p.name}")

    if WF_QWEN21:
        for src_name, dst_name in [
            ("image_qwen_image_2_1_t2i.json", "02_Qwen-Image-2.1_T2I.json"),
            ("image_qwen_image_2_1_image_edit.json", "03_Qwen-Image-2.1_Edit.json"),
        ]:
            p = _fetch_template(src_name, dst_name)
            if p:
                installed.append(p)

    if WF_QWEN_TO_H3:
        p = WF_DIR / "04_Qwen-Image-2.1_to_MiniMax-H3_I2V.json"
        wf_txt = zlib.decompress(base64.b64decode(QWEN_TO_H3_Z64)).decode("utf-8")
        # Share the INT8 Qwen-Image-2.1 weights with 02/03 workflows (saves ~30 GB disk & VRAM).
        wf_txt = wf_txt.replace("qwen_image_2.1_bf16.safetensors", "qwen_image_2.1_int8_convrot.safetensors")
        wf_txt = wf_txt.replace("qwen3vl_8b_bf16.safetensors", "qwen3vl_8b_int8_convrot.safetensors")
        p.write_text(wf_txt, encoding="utf-8")
        installed.append(p)
        log_step(f"Installed workflow: {p.name}")

    if WF_WAN22_I2V:
        for src_name, dst_name in [
            ("video_wan2_2_14B_i2v.json", "05_Wan2.2_14B_I2V.json"),
            ("video_wan2_2_14B_flf2v.json", "06_Wan2.2_14B_FLF2V.json"),
        ]:
            p = _fetch_template(src_name, dst_name)
            if p:
                installed.append(p)

    if WF_LTX23:
        for src_name, dst_name in [
            ("video_ltx_2_audio_to_video.json", "07_LTX-2_Audio-to-Video.json"),
            ("template_ltx2_3_ic_lora_ingredients.json", "08_LTX-2.3_IC-LoRA.json"),
        ]:
            p = _fetch_template(src_name, dst_name)
            if p:
                installed.append(p)

    if WF_ZIMAGE:
        p = _fetch_template("image_z_image.json", "09_Z-Image_Fast.json")
        if p:
            installed.append(p)

    return installed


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


def _collect_models_from_workflows(wf_paths: list[Path]) -> list[dict[str, Any]]:
    tasks: list[dict[str, Any]] = []
    seen_targets: set[str] = set()

    def add_task(label: str, repo_id: str, rev: str, filename: str, target_dir: Path) -> None:
        target = target_dir / label
        key = str(target)
        if key in seen_targets:
            return
        seen_targets.add(key)
        tasks.append({
            "label": label,
            "repo_id": repo_id,
            "revision": rev,
            "filename": filename,
            "target": target,
        })

    # 1. Auto-extract every model referenced in installed workflow JSONs (including subgraphs!)
    for wfp in wf_paths:
        try:
            wf = json.loads(wfp.read_text(encoding="utf-8"))
        except Exception:
            continue
        all_nodes = list(wf.get("nodes", []))
        for sg in wf.get("definitions", {}).get("subgraphs", []):
            all_nodes.extend(sg.get("nodes", []))
        for node in all_nodes:
            for m in node.get("properties", {}).get("models", []):
                url = m.get("url", "")
                name = m.get("name", "")
                directory = m.get("directory", "diffusion_models")
                if not url or not name:
                    continue
                parsed = urlparse(url)
                parts = [unquote(x) for x in parsed.path.strip("/").split("/") if x]
                if len(parts) < 5 or parts[2] not in ("resolve", "blob", "raw"):
                    continue
                repo_id = f"{parts[0]}/{parts[1]}"
                rev = parts[3]
                rf = "/".join(parts[4:])
                add_task(name, repo_id, rev, rf, MODELS_DIR / directory)

    # 2. Explicit LoRAs & models required by pixelaigc MiniMax-H3 & Qwen-Image-2.1 packs
    if WF_PIXELAIGC_H3:
        add_task(
            "minimax_h3_turbo_4step_ema_ckpt850.safetensors",
            "larryvrh/MiniMax-H3-Turbo-Lora",
            "main",
            "minimax_h3_turbo_4step_ema_ckpt850.safetensors",
            MODELS_DIR / "loras",
        )
        add_task(
            "HMNSFW-Extreme-Realism.safetensors",
            "Sentinel7/h3",
            "main",
            "2834417/3446189/HMNSFW-Extreme-Realism.safetensors",
            MODELS_DIR / "loras",
        )

    if WF_QWEN21:
        add_task(
            "chatrlabs-omni-lora-v0.1-bf16.safetensors",
            "chatrlabs/Qwen-Image-2.1-Uncensored-Omni-LoRA-v0.1",
            "main",
            "chatrlabs-omni-lora-v0.1-bf16.safetensors",
            MODELS_DIR / "loras",
        )
        add_task(
            "NSFW Qwen Lora.safetensors",
            "f23gg/NSFW-LORA-Qwen-Image-2.1",
            "main",
            "NSFW Qwen Lora.safetensors",
            MODELS_DIR / "loras",
        )

    if WF_QWEN_TO_H3:
        qwen_rev = "a8342359c61979b06a8dafb1a47991fe1f30e994"
        add_task(
            "qwen_image_2.1_int8_convrot.safetensors",
            "Comfy-Org/Qwen-Image-2.1",
            qwen_rev,
            "diffusion_models/qwen_image_2.1_int8_convrot.safetensors",
            MODELS_DIR / "diffusion_models",
        )
        add_task(
            "qwen3vl_8b_int8_convrot.safetensors",
            "Comfy-Org/Qwen-Image-2.1",
            qwen_rev,
            "text_encoders/qwen3vl_8b_int8_convrot.safetensors",
            MODELS_DIR / "text_encoders",
        )
        add_task(
            "qwen_image_2.1_vae_bf16.safetensors",
            "Comfy-Org/Qwen-Image-2.1",
            qwen_rev,
            "vae/qwen_image_2.1_vae_bf16.safetensors",
            MODELS_DIR / "vae",
        )

    # 3. Optional user extra LoRAs
    if EXTRA_LORAS:
        from huggingface_hub import HfApi

        api = HfApi(token=HF_TOKEN or None)
        for raw in [s.strip() for s in EXTRA_LORAS.split(",") if s.strip()]:
            repo_id, rev, subpath = "", "main", ""
            if raw.startswith("http://") or raw.startswith("https://"):
                parts = [unquote(p) for p in urlparse(raw).path.strip("/").split("/") if p]
                if len(parts) >= 2:
                    repo_id = f"{parts[0]}/{parts[1]}"
                    if len(parts) >= 4 and parts[2] in ("blob", "tree", "resolve", "raw"):
                        rev = parts[3]
                        subpath = "/".join(parts[4:])
            elif ":" in raw:
                repo_id, subpath = [x.strip() for x in raw.split(":", 1)]
            elif "/" in raw:
                repo_id = raw.strip("/")
            if not repo_id:
                continue
            try:
                if subpath.lower().endswith(".safetensors"):
                    add_task(os.path.basename(subpath), repo_id, rev, subpath, MODELS_DIR / "loras")
                else:
                    folder = subpath.rsplit("/", 1)[0] if ("." in subpath.rsplit("/", 1)[-1] and "/" in subpath) else subpath
                    prefix = f"{folder.strip('/')}/" if folder.strip("/") else ""
                    info = api.model_info(repo_id, revision=rev, files_metadata=False)
                    for s in info.siblings:
                        if s.rfilename.lower().endswith(".safetensors") and (not prefix or s.rfilename.startswith(prefix)):
                            add_task(os.path.basename(s.rfilename), repo_id, rev, s.rfilename, MODELS_DIR / "loras")
            except Exception as exc:
                log_step(f"Warning: extra LoRA parse failed for {raw}: {exc}")

    return tasks


def _sync_models(wf_paths: list[Path], update_run_status: bool = False) -> None:
    from concurrent.futures import ThreadPoolExecutor, as_completed

    _sync_busy.set()
    try:
        tasks = _collect_models_from_workflows(wf_paths)
        total = len(tasks)
        log_step(f"Deduplicated model download queue: {total} file(s) (3x concurrent).")
        if update_run_status and total > 0:
            write_status("running", "models", f"Syncing {total} deduplicated models (3x concurrent) ...", progress=0.02)

        completed = 0
        progress_lock = threading.Lock()

        def _download_one(idx: int, item: dict[str, Any]) -> None:
            nonlocal completed
            target: Path = item["target"]
            label = item["label"]
            if target.is_file() and target.stat().st_size > 1024:
                log_step(f"[{idx}/{total}] {label} already present.")
            else:
                free_gb = shutil.disk_usage("/content").free / (1024**3)
                if free_gb < 6.0:
                    log_step(f"Warning: low disk ({free_gb:.1f} GB free), skipping {label}.")
                else:
                    log_step(f"[{idx}/{total}] Downloading {label} ({free_gb:.1f} GB free) ...")
                    target.parent.mkdir(parents=True, exist_ok=True)
                    try:
                        dl = _hf_download_fast(
                            repo_id=item["repo_id"],
                            filename=item["filename"],
                            revision=item["revision"],
                            local_dir=str(target.parent),
                        )
                        if dl != target:
                            dl.replace(target)
                    except Exception as exc:
                        log_step(f"Warning: failed downloading {label}: {exc}")
            with progress_lock:
                completed += 1
                if update_run_status:
                    write_status(
                        "running",
                        "models",
                        f"Synced {completed}/{total}: {label}",
                        progress=completed / max(1, total),
                    )

        with ThreadPoolExecutor(max_workers=3) as pool:
            futs = [pool.submit(_download_one, idx, item) for idx, item in enumerate(tasks, start=1)]
            for f in as_completed(futs):
                f.result()

        try:
            urllib.request.urlopen(f"http://127.0.0.1:{COMFY_PORT}/object_info", timeout=15).read()
        except Exception:
            pass
        log_step(f"Model sync complete ({total} files checked).")
        if update_run_status:
            write_status("running", "models", f"All {total} models synced", progress=1.0)
    finally:
        _sync_busy.clear()


def _start_cloudflare_tunnel(port: int) -> str:
    """Best-effort trycloudflare.com HTTPS tunnel so users have a direct URL even if Colab SSH returns 403."""
    cf_bin = Path("/usr/local/bin/cloudflared")
    if not cf_bin.is_file():
        cf_bin = Path("/tmp/cloudflared")
    if not cf_bin.is_file() or cf_bin.stat().st_size < 1_000_000:
        try:
            url = "https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-linux-amd64"
            log_step("Downloading cloudflared for backup HTTPS tunnel ...")
            urllib.request.urlretrieve(url, str(cf_bin))
            cf_bin.chmod(0o755)
        except Exception as exc:
            log_step(f"Warning: failed to download cloudflared: {exc}")
            return ""

    _kill_matching_procs(["cloudflared tunnel"])
    cf_log_path = Path("/tmp/comfyui-hub-cloudflared.log")
    pattern = re.compile(r"https://[a-z0-9-]+\.trycloudflare\.com")
    for attempt in range(1, 3):
        try:
            cf_log = open(cf_log_path, "wb")
            cf_proc = subprocess.Popen(
                [str(cf_bin), "tunnel", "--no-autoupdate", "--url", f"http://127.0.0.1:{port}"],
                stdout=cf_log,
                stderr=subprocess.STDOUT,
                start_new_session=True,
            )
            _child_procs.append(cf_proc)
            deadline = time.time() + 25
            while time.time() < deadline:
                if cf_proc.poll() is not None:
                    break
                try:
                    txt = cf_log_path.read_text(encoding="utf-8", errors="ignore")
                    m = pattern.search(txt)
                    if m:
                        tunnel_url = m.group(0)
                        log_step(f"Backup Cloudflare HTTPS tunnel ready: {tunnel_url}")
                        return tunnel_url
                except OSError:
                    pass
                time.sleep(1.0)
            try:
                cf_proc.terminate()
            except OSError:
                pass
        except Exception as exc:
            log_step(f"Warning: cloudflared attempt {attempt} failed: {exc}")
        time.sleep(2.0)
    log_step("Warning: backup Cloudflare tunnel did not yield a URL; local SSH endpoint still active.")
    return ""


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

    write_status("running", "install", "Installing ComfyUI & selected custom nodes ...", progress=0.1)
    _kill_matching_procs(["/content/ComfyUI/main.py", "SwarmUI.dll", "media_server:app", "open-webui serve"])
    try:
        _ensure_comfyui_and_nodes()
    except Exception as exc:
        fail("install", f"Install failed: {exc}")

    write_status("running", "workflows", "Installing selected workflow templates ...", progress=0.5)
    try:
        wf_paths = _install_selected_workflows()
    except Exception as exc:
        fail("workflows", f"Workflow install failed: {exc}")

    write_status("running", "server", f"Starting ComfyUI on 127.0.0.1:{COMFY_PORT} ...", progress=0.5)
    comfy_log = open("/content/ComfyUI/comfyui-hub.log", "wb")
    proc = subprocess.Popen(
        [sys.executable, str(COMFY_DIR / "main.py"), "--listen", "127.0.0.1", "--port", str(COMFY_PORT)],
        cwd=str(COMFY_DIR),
        stdout=comfy_log,
        stderr=subprocess.STDOUT,
        start_new_session=True,
    )
    _child_procs.append(proc)
    if not _wait_http(f"http://127.0.0.1:{COMFY_PORT}/system_stats", timeout_s=180):
        fail("server", f"ComfyUI failed to start on port {COMFY_PORT}. Check /content/ComfyUI/comfyui-hub.log")
    log_step(f"ComfyUI is online on 127.0.0.1:{COMFY_PORT}.")

    public_url = _start_cloudflare_tunnel(COMFY_PORT) if CF_TUNNEL else ""

    if BG_MODEL_SYNC:
        write_status("running", "models", "Starting background model sync ...", progress=0.5)
        threading.Thread(target=_sync_models, args=(wf_paths, False), daemon=True).start()
    else:
        _sync_models(wf_paths, update_run_status=True)

    setup_done.set()
    outputs: dict[str, Any] = {
        "port": COMFY_PORT,
        "workflows_installed": ", ".join(p.name for p in wf_paths) or "none",
        "model_sync": "background" if BG_MODEL_SYNC else "complete",
    }
    if public_url:
        outputs["public_url"] = public_url
    write_status("ready", "models", f"ComfyUI Workflow Hub ready ({len(wf_paths)} workflows)", progress=1.0, outputs=outputs)
    log_step(f"READY! Installed {len(wf_paths)} workflow(s): {[p.name for p in wf_paths]}")

    while not _stop_event.is_set():
        if proc.poll() is not None:
            fail("server", f"ComfyUI exited unexpectedly (code {proc.returncode})")
        time.sleep(5)


if __name__ == "__main__":
    main()
