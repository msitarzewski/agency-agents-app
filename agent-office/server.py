"""Agent Office server.

  POST /agent        AG-UI endpoint (RunAgentInput in, SSE event stream out)
  GET  /api/catalog  the persona roster and divisions, for drawing the floor
  GET  /api/status   live vs demo mode and the model in use
  GET  /             the office UI (web/)

Run:  uv run uvicorn server:app --port 8787
"""

from __future__ import annotations

from pathlib import Path

from ag_ui.core import RunAgentInput, RunErrorEvent
from ag_ui.encoder import EventEncoder
from fastapi import FastAPI, Request
from fastapi.responses import StreamingResponse
from fastapi.staticfiles import StaticFiles

from catalog import load_catalog
from office import make_engine, run_office

catalog = load_catalog()
engine = make_engine()

app = FastAPI(title="Agent Office", version="0.1.0")


@app.get("/api/status")
def status() -> dict:
    return {"mode": engine.mode, "model": engine.model, "agents": len(catalog.personas)}


@app.get("/api/catalog")
def get_catalog() -> dict:
    return catalog.public()


@app.post("/agent")
async def agent(run: RunAgentInput, request: Request) -> StreamingResponse:
    encoder = EventEncoder(accept=request.headers.get("accept"))

    async def stream():
        try:
            async for event in run_office(run, catalog, engine):
                if await request.is_disconnected():
                    break
                yield encoder.encode(event)
        except Exception as exc:  # surface unexpected failures to the client as a protocol error
            yield encoder.encode(RunErrorEvent(message=f"Office crashed: {exc}", code="internal_error"))
            raise

    return StreamingResponse(stream(), media_type=encoder.get_content_type(), headers={"Cache-Control": "no-cache"})


app.mount("/", StaticFiles(directory=Path(__file__).parent / "web", html=True), name="web")
