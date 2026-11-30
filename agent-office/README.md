# Agent Office

An [AG-UI](https://docs.ag-ui.com) office for the agency-agents catalog. Give it a brief, and:

1. The **Agents Orchestrator** persona reads it and pulls a team of 1–4 specialists off the floor.
2. The team works the brief **in parallel**. Each agent's text streams into its seat in the project room.
3. The orchestrator **synthesizes** the team's notes into one answer.

The floor shows every persona bundled with the app (`src-tauri/resources/corpus-baseline`, 282 agents in 18
divisions). The office reads that directory directly, so it always staffs the same agents the installer offers.

## Run

```sh
cd agent-office
uv run uvicorn server:app --port 8787
# open http://localhost:8787
```

- **Live mode:** set `ANTHROPIC_API_KEY` (or log in with `ant auth login`) before starting. Agents run on
  `claude-opus-5-5`, with server-side refusal fallback turned on.
- **Demo mode:** used automatically when no credentials are found, or forced with `OFFICE_DEMO=1`. Teams are
  picked by keyword match, and desk notes are quoted from the persona files. The badge in the top bar and the
  text itself both say so. Use it to look at the UI, not to judge the output.

| Env var | Default | Purpose |
|---|---|---|
| `OFFICE_MODEL` | `claude-opus-5-5` | Model for the lead and the team |
| `OFFICE_EFFORT` | `medium` | Effort for team members and synthesis (planning always runs at `low`) |
| `OFFICE_DEMO` | unset | `1` forces demo mode |
| `OFFICE_CORPUS_DIR` | bundled corpus | Point at a full `agency-agents` clone instead |

Add `?brief=...` to the URL to start a run when the page loads.

## AG-UI surface

`POST /agent` takes a standard `RunAgentInput` and streams AG-UI events over SSE, so any AG-UI client
(CopilotKit, `@ag-ui/client`, …) can drive the office. The bundled UI in `web/` is a small dependency-free client.

| Phase | Events |
|---|---|
| Start | `RUN_STARTED`, `STATE_SNAPSHOT` |
| Planning | `STEP_STARTED plan`, `TOOL_CALL_START/ARGS/END/RESULT` (`assign_team`), `STATE_DELTA /team` |
| Team | per agent: `SUBAGENT_STARTED`, `TEXT_MESSAGE_*` tagged with `subagentRunId`, `STATE_DELTA /team/i/status`, `SUBAGENT_FINISHED` or `SUBAGENT_ERROR` |
| Synthesis | `TEXT_MESSAGE_*` with no `subagentRunId`: the final assistant message |
| End | `RUN_FINISHED`, or `RUN_ERROR` |

Shared state (`STATE_SNAPSHOT` / `STATE_DELTA` as JSON Patch):

```json
{ "mode": "live", "model": "claude-opus-5-5", "phase": "planning|working|synthesizing|done|error",
  "brief": "…", "plan": "…",
  "lead": { "slug": "agents-orchestrator", "name": "…", "emoji": "…", "status": "planning|waiting|synthesizing|done" },
  "team": [{ "slug": "…", "name": "…", "emoji": "…", "division": "…", "task": "…",
             "status": "queued|working|done|error", "runId": "sub_…" }] }
```

Other endpoints: `GET /api/catalog` (roster and divisions) and `GET /api/status` (mode and model).

## Files

- `catalog.py`: loads the persona markdown and division metadata from the Tauri app's bundled data
- `office.py`: the lead → team → synthesis run, emitted as AG-UI events; `ClaudeEngine` / `DemoEngine`
- `server.py`: FastAPI app with the AG-UI endpoint, and serves `web/`
- `web/`: the office UI (floor plan, project room, conversation, live AG-UI event log)
