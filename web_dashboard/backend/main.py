"""FastAPI application entrypoint for the crypto_quant_framework web dashboard.

Run with (from the project root, so ``core``/``risk``/``strategy``/
``exchange_interface``/``web_dashboard`` all resolve as top-level
packages exactly like ``tests/`` already assumes):

    DASHBOARD_API_TOKEN=<secret> uvicorn web_dashboard.backend.main:app --host 127.0.0.1 --port 8787

Every ``/api/dashboard`` route requires ``Authorization: Bearer $DASHBOARD_API_TOKEN``
and is refused (503) when that variable is unset -- see ``auth.py``.

See web_dashboard/README.md for the Docker route and full details.
"""
from __future__ import annotations

from pathlib import Path

from fastapi import FastAPI
from fastapi.responses import FileResponse
from fastapi.staticfiles import StaticFiles

from web_dashboard.backend.routes import router

FRONTEND_DIR = Path(__file__).resolve().parent.parent / "frontend"

app = FastAPI(
    title="Crypto Quant Framework — Web Dashboard",
    description=(
        "轻量级只读可视化 + 半自动调仓 + 策略参数调整看板。"
        "不支持手动输入仓位、不支持编辑策略代码——见 web_dashboard/README.md。"
    ),
    version="0.1.0",
)

app.include_router(router)

if FRONTEND_DIR.joinpath("static").is_dir():
    app.mount("/static", StaticFiles(directory=str(FRONTEND_DIR / "static")), name="static")


@app.get("/", include_in_schema=False)
def index() -> FileResponse:
    return FileResponse(str(FRONTEND_DIR / "index.html"))


@app.get("/healthz", include_in_schema=False)
def healthz() -> dict:
    return {"status": "ok"}
