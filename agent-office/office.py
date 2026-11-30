"""The office: turns one AG-UI run into a lead -> team -> synthesis workflow.

Flow for every run:
  1. The lead (Agents Orchestrator persona) reads the brief and staffs a team
     from the catalog. Surfaced as an `assign_team` tool call.
  2. Each team member works in parallel as an AG-UI sub-agent, streaming text
     tagged with its `subagent_run_id`.
  3. The lead synthesizes the team's output into the final assistant message.

Office state (who is on the team, what they are doing) is shared with the
client through STATE_SNAPSHOT / STATE_DELTA (JSON Patch).

Two engines produce the text: `ClaudeEngine` (live, Anthropic API) and
`DemoEngine` (no credentials; text is quoted from the persona files and
labelled as such).
"""

from __future__ import annotations

import asyncio
import json
import os
import re
import uuid
from collections.abc import AsyncIterator
from pathlib import Path
from typing import Any

from ag_ui.core import (
    BaseEvent,
    RunAgentInput,
    RunErrorEvent,
    RunFinishedEvent,
    RunStartedEvent,
    StateDeltaEvent,
    StateSnapshotEvent,
    StepFinishedEvent,
    StepStartedEvent,
    SubagentErrorEvent,
    SubagentFinishedEvent,
    SubagentStartedEvent,
    TextMessageContentEvent,
    TextMessageEndEvent,
    TextMessageStartEvent,
    ToolCallArgsEvent,
    ToolCallEndEvent,
    ToolCallResultEvent,
    ToolCallStartEvent,
)

from catalog import Catalog, Persona

MAX_TEAM = 4
MODEL = os.environ.get("OFFICE_MODEL", "claude-opus-5-5")
WORKER_EFFORT = os.environ.get("OFFICE_EFFORT", "medium")


def _id(prefix: str) -> str:
    return f"{prefix}_{uuid.uuid4().hex[:12]}"


def has_claude_credentials() -> bool:
    if os.environ.get("OFFICE_DEMO") == "1":
        return False
    if os.environ.get("ANTHROPIC_API_KEY") or os.environ.get("ANTHROPIC_AUTH_TOKEN"):
        return True
    return (Path.home() / ".config" / "anthropic").exists()


# --------------------------------------------------------------------------- #
# Engines
# --------------------------------------------------------------------------- #


class OfficeError(Exception):
    pass


class ClaudeEngine:
    mode = "live"

    def __init__(self) -> None:
        import anthropic

        self._anthropic = anthropic
        self.client = anthropic.AsyncAnthropic()
        self.model = MODEL

    def _common(self) -> dict[str, Any]:
        # Server-side refusal fallback: a declined request is re-run on a
        # fallback model inside the same call.
        return {
            "model": self.model,
            "betas": ["server-side-fallback-2026-07-01"],
            "fallbacks": "default",
        }

    async def plan(self, catalog: Catalog, brief: str, history: str) -> dict:
        roster = "\n".join(
            f"{p.slug} | {p.name} | {p.division} | {p.description[:180]}"
            for p in catalog.personas.values()
            if p.slug != catalog.lead.slug
        )
        system = [
            {"type": "text", "text": catalog.lead.body},
            {
                "type": "text",
                "text": (
                    "You run an office of specialist agents. Staff the smallest team that can do the "
                    f"brief well: 1 to {MAX_TEAM} agents, each with a distinct, concrete assignment. "
                    "Use only slugs from this roster (slug | name | division | description):\n\n" + roster
                ),
                "cache_control": {"type": "ephemeral"},
            },
        ]
        schema = {
            "type": "object",
            "properties": {
                "plan": {"type": "string", "description": "One or two sentences on how the team will tackle it."},
                "team": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "slug": {"type": "string"},
                            "task": {"type": "string"},
                        },
                        "required": ["slug", "task"],
                        "additionalProperties": False,
                    },
                },
            },
            "required": ["plan", "team"],
            "additionalProperties": False,
        }
        content = f"Brief:\n{brief}"
        if history:
            content = f"Earlier conversation:\n{history}\n\n{content}"
        try:
            async with self.client.beta.messages.stream(
                **self._common(),
                max_tokens=16000,
                system=system,
                output_config={"effort": "low", "format": {"type": "json_schema", "schema": schema}},
                messages=[{"role": "user", "content": content}],
            ) as stream:
                final = await stream.get_final_message()
        except self._anthropic.APIError as exc:
            raise OfficeError(f"Planning failed: {exc}") from exc
        if final.stop_reason == "refusal":
            raise OfficeError("The lead declined this brief.")
        text = next((b.text for b in final.content if b.type == "text"), "")
        try:
            return json.loads(text)
        except json.JSONDecodeError as exc:
            raise OfficeError("The lead returned an unreadable plan.") from exc

    async def stream_text(self, system: str, prompt: str) -> AsyncIterator[str]:
        try:
            async with self.client.beta.messages.stream(
                **self._common(),
                max_tokens=64000,
                system=system,
                output_config={"effort": WORKER_EFFORT},
                messages=[{"role": "user", "content": prompt}],
            ) as stream:
                async for text in stream.text_stream:
                    yield text
                final = await stream.get_final_message()
        except self._anthropic.APIError as exc:
            raise OfficeError(str(exc)) from exc
        if final.stop_reason == "refusal":
            raise OfficeError("Declined by safety classifier.")


_WORD = re.compile(r"[a-z0-9]+")
_STOP = set("the a an and or of to for in on with my our we i is are be it this that me how can you your".split())


class DemoEngine:
    """Runs the office without an API key. Nothing here is model output."""

    mode = "demo"
    model = "demo"

    async def plan(self, catalog: Catalog, brief: str, history: str) -> dict:
        words = {w for w in _WORD.findall(brief.lower()) if w not in _STOP and len(w) > 2}
        scored: list[tuple[int, Persona]] = []
        for p in catalog.personas.values():
            if p.slug == catalog.lead.slug:
                continue
            hay = set(_WORD.findall(f"{p.name} {p.description} {p.vibe} {p.division}".lower()))
            name_words = set(_WORD.findall(p.name.lower()))
            # Name matches count most; name words the brief never mentions
            # (e.g. "Blockchain" for an API brief) count against the persona.
            name_score = 3 * len(words & name_words) - len(name_words - words)
            score = name_score + len(words & hay) if words & hay else 0
            if score:
                scored.append((score, p))
        scored.sort(key=lambda sp: (-sp[0], sp[1].name))
        team, seen_divisions = [], set()
        for _, p in scored:
            if p.division in seen_divisions and len(scored) > MAX_TEAM:
                continue
            team.append(p)
            seen_divisions.add(p.division)
            if len(team) == 3:
                break
        if not team:
            fallback = ["product-manager", "engineering-software-architect", "design-ux-researcher"]
            team = [catalog.personas[s] for s in fallback if s in catalog.personas][:3] or list(catalog.personas.values())[:3]
        return {
            "plan": "Demo mode: team picked by keyword match against the catalog.",
            "team": [{"slug": p.slug, "task": f"Cover the {p.name.lower()} angle of the brief."} for p in team],
        }

    @staticmethod
    def _bullets(body: str, limit: int = 4) -> list[str]:
        lines = [ln.strip()[2:].strip() for ln in body.splitlines() if ln.strip().startswith("- ")]
        return [ln for ln in lines if 12 < len(ln) < 200][:limit]

    def persona_text(self, persona: Persona, task: str) -> str:
        bullets = "\n".join(f"- {b}" for b in self._bullets(persona.body))
        return (
            f"**{persona.name}** {persona.emoji}: {persona.vibe or persona.description}\n\n"
            f"Assignment: {task}\n\nWhat I bring, from my persona file:\n{bullets}\n\n"
            "_Demo mode: no Anthropic credentials found, so this text is quoted from the persona file, "
            "not generated._"
        )

    async def stream_text(self, system: str, prompt: str) -> AsyncIterator[str]:
        # In demo mode the caller passes the finished text as `prompt`.
        for token in re.findall(r"\S+\s*", prompt):
            await asyncio.sleep(0.035)
            yield token


def make_engine() -> ClaudeEngine | DemoEngine:
    return ClaudeEngine() if has_claude_credentials() else DemoEngine()


# --------------------------------------------------------------------------- #
# Run
# --------------------------------------------------------------------------- #


def _text_of(message: Any) -> str:
    content = getattr(message, "content", "")
    if isinstance(content, str):
        return content
    return "".join(getattr(part, "text", "") for part in content or [])


WORKER_RULES = (
    "\n\n---\nYou are working in a shared office on a team brief. Stay in your specialty, be concrete, "
    "and keep your contribution under 250 words of Markdown. Do not repeat the brief back."
)
SYNTH_RULES = (
    "\n\n---\nYou lead this office. Combine your team's contributions into one answer for the user: "
    "resolve conflicts, keep the strongest specifics, credit agents by name where useful. Markdown, under 400 words."
)


async def run_office(run: RunAgentInput, catalog: Catalog, engine: ClaudeEngine | DemoEngine) -> AsyncIterator[BaseEvent]:
    thread_id, run_id = run.thread_id, run.run_id
    user_msgs = [m for m in run.messages if m.role == "user"]
    brief = _text_of(user_msgs[-1]).strip() if user_msgs else ""
    history = "\n".join(
        f"{m.role}: {_text_of(m)[:1500]}" for m in run.messages[:-1] if m.role in ("user", "assistant")
    )[-6000:]

    lead = catalog.lead
    state: dict[str, Any] = {
        "mode": engine.mode,
        "model": engine.model,
        "phase": "planning",
        "brief": brief,
        "plan": "",
        "lead": {"slug": lead.slug, "name": lead.name, "emoji": lead.emoji, "status": "planning"},
        "team": [],
    }

    yield RunStartedEvent(thread_id=thread_id, run_id=run_id)
    yield StateSnapshotEvent(snapshot=state)

    if not brief:
        yield RunErrorEvent(message="Send a brief for the office to work on.", code="empty_brief")
        return

    try:
        # 1. Plan -------------------------------------------------------------
        yield StepStartedEvent(step_name="plan")
        plan = await engine.plan(catalog, brief, history)
        members = []
        for item in plan.get("team", []):
            p = catalog.personas.get(str(item.get("slug", "")))
            if p and p.slug != lead.slug and all(m["slug"] != p.slug for m in members):
                members.append(
                    {
                        "slug": p.slug,
                        "name": p.name,
                        "emoji": p.emoji,
                        "division": p.division,
                        "task": str(item.get("task", "")).strip(),
                        "status": "queued",
                        "runId": _id("sub"),
                    }
                )
            if len(members) == MAX_TEAM:
                break
        if not members:
            raise OfficeError("The lead could not staff a team for this brief.")

        tool_id = _id("call")
        args = json.dumps({"team": [{"slug": m["slug"], "task": m["task"]} for m in members]})
        yield ToolCallStartEvent(tool_call_id=tool_id, tool_call_name="assign_team")
        yield ToolCallArgsEvent(tool_call_id=tool_id, delta=args)
        yield ToolCallEndEvent(tool_call_id=tool_id)
        yield ToolCallResultEvent(
            message_id=_id("tool"), tool_call_id=tool_id, content=f"Staffed {len(members)} agents.", role="tool"
        )
        state["team"], state["plan"], state["phase"] = members, str(plan.get("plan", "")), "working"
        state["lead"]["status"] = "waiting"
        yield StateDeltaEvent(
            delta=[
                {"op": "replace", "path": "/team", "value": members},
                {"op": "replace", "path": "/plan", "value": state["plan"]},
                {"op": "replace", "path": "/phase", "value": "working"},
                {"op": "replace", "path": "/lead/status", "value": "waiting"},
            ]
        )
        yield StepFinishedEvent(step_name="plan")

        # 2. Team works in parallel ----------------------------------------
        yield StepStartedEvent(step_name="team")
        queue: asyncio.Queue[BaseEvent | None] = asyncio.Queue()
        outputs: dict[str, str] = {}

        async def work(index: int, member: dict) -> None:
            persona = catalog.personas[member["slug"]]
            sub = member["runId"]
            await queue.put(SubagentStartedEvent(subagent_run_id=sub, name=persona.name, description=member["task"]))
            await queue.put(StateDeltaEvent(delta=[{"op": "replace", "path": f"/team/{index}/status", "value": "working"}]))
            msg_id = _id("msg")
            await queue.put(TextMessageStartEvent(message_id=msg_id, role="assistant", name=persona.name, subagent_run_id=sub))
            if engine.mode == "demo":
                system, prompt = "", engine.persona_text(persona, member["task"])
            else:
                system = persona.body + WORKER_RULES
                prompt = f"Team brief:\n{brief}\n\nThe lead's plan: {state['plan']}\n\nYour assignment: {member['task']}"
            chunks: list[str] = []
            try:
                async for delta in engine.stream_text(system, prompt):
                    chunks.append(delta)
                    await queue.put(TextMessageContentEvent(message_id=msg_id, delta=delta, subagent_run_id=sub))
                outputs[persona.name] = "".join(chunks)
                await queue.put(TextMessageEndEvent(message_id=msg_id, subagent_run_id=sub))
                await queue.put(StateDeltaEvent(delta=[{"op": "replace", "path": f"/team/{index}/status", "value": "done"}]))
                await queue.put(SubagentFinishedEvent(subagent_run_id=sub, outcome={"type": "success"}))
            except OfficeError as exc:
                await queue.put(TextMessageEndEvent(message_id=msg_id, subagent_run_id=sub))
                await queue.put(StateDeltaEvent(delta=[{"op": "replace", "path": f"/team/{index}/status", "value": "error"}]))
                await queue.put(SubagentErrorEvent(subagent_run_id=sub, message=str(exc)))

        async def supervise() -> None:
            try:
                await asyncio.gather(*(work(i, m) for i, m in enumerate(members)))
            finally:
                await queue.put(None)

        supervisor = asyncio.create_task(supervise())
        try:
            while (event := await queue.get()) is not None:
                yield event
        finally:
            if not supervisor.done():
                supervisor.cancel()
        yield StepFinishedEvent(step_name="team")

        if not outputs:
            raise OfficeError("Every agent on the team failed.")

        # 3. Lead synthesizes -------------------------------------------------
        yield StepStartedEvent(step_name="synthesize")
        yield StateDeltaEvent(
            delta=[
                {"op": "replace", "path": "/phase", "value": "synthesizing"},
                {"op": "replace", "path": "/lead/status", "value": "synthesizing"},
            ]
        )
        final_id = _id("msg")
        yield TextMessageStartEvent(message_id=final_id, role="assistant", name=lead.name)
        if engine.mode == "demo":
            names = ", ".join(f"{m['emoji']} {m['name']}" for m in members if m["name"] in outputs)
            system, prompt = "", (
                f"**{lead.name}**: I staffed {names} on: _{brief}_\n\n"
                "Their notes are on the project-room desks. Add an `ANTHROPIC_API_KEY` and restart to have "
                "the team actually work the brief and for me to write a real synthesis.\n\n"
                "_Demo mode: this summary is a template, not generated._"
            )
        else:
            system = lead.body + SYNTH_RULES
            contributions = "\n\n".join(f"## {name}\n{text}" for name, text in outputs.items())
            prompt = f"Brief:\n{brief}\n\nYour plan: {state['plan']}\n\nTeam contributions:\n\n{contributions}"
        async for delta in engine.stream_text(system, prompt):
            yield TextMessageContentEvent(message_id=final_id, delta=delta)
        yield TextMessageEndEvent(message_id=final_id)
        yield StepFinishedEvent(step_name="synthesize")

        yield StateDeltaEvent(
            delta=[
                {"op": "replace", "path": "/phase", "value": "done"},
                {"op": "replace", "path": "/lead/status", "value": "done"},
            ]
        )
        yield RunFinishedEvent(thread_id=thread_id, run_id=run_id, outcome={"type": "success"})
    except OfficeError as exc:
        yield StateDeltaEvent(delta=[{"op": "replace", "path": "/phase", "value": "error"}])
        yield RunErrorEvent(message=str(exc), code="office_error")
