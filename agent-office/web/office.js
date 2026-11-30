// Agent Office: a dependency-free AG-UI client.
// Sends RunAgentInput to POST /agent, reads the SSE event stream, keeps shared
// state in sync via STATE_SNAPSHOT / STATE_DELTA (JSON Patch), and routes
// sub-agent text (subagentRunId) to the matching desk in the project room.
(() => {
  "use strict";

  const $ = (id) => document.getElementById(id);
  const el = (tag, cls, text) => {
    const n = document.createElement(tag);
    if (cls) n.className = cls;
    if (text != null) n.textContent = text;
    return n;
  };
  const uid = (p) => `${p}_${Math.random().toString(36).slice(2, 10)}${Date.now().toString(36)}`;
  const reducedMotion = matchMedia("(prefers-reduced-motion: reduce)").matches;

  // ------------------------------------------------------------------ state
  const threadId = uid("thread");
  const messages = []; // AG-UI message history sent with every run
  let catalog = { agents: [], divisions: [] };
  let bySlug = new Map();
  let divColor = new Map();
  let divLabel = new Map();
  let officeState = {};
  let running = false;
  let eventCount = 0;

  const seats = new Map();      // runId -> { root, body, buf }
  const textTargets = new Map(); // messageId -> { body, buf, final }

  // ------------------------------------------------------------------ theme
  const themeBtn = $("theme");
  try {
    const saved = localStorage.getItem("office-theme");
    if (saved) document.documentElement.dataset.theme = saved;
  } catch {}
  themeBtn.addEventListener("click", () => {
    const cur = document.documentElement.dataset.theme
      || (matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : "light");
    const next = cur === "dark" ? "light" : "dark";
    document.documentElement.dataset.theme = next;
    try { localStorage.setItem("office-theme", next); } catch {}
  });

  // --------------------------------------------------------------- markdown
  const esc = (s) => s.replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));
  const inline = (s) => esc(s)
    .replace(/`([^`]+)`/g, "<code>$1</code>")
    .replace(/\*\*([^*]+)\*\*/g, "<strong>$1</strong>")
    .replace(/(^|[^\w*])\*([^*\n]+)\*(?!\w)/g, "$1<em>$2</em>")
    .replace(/(^|[^\w])_([^_\n]+)_(?!\w)/g, "$1<em>$2</em>");

  function markdown(src) {
    const out = [];
    const lines = src.replace(/\r/g, "").split("\n");
    let list = null, para = [], code = null;
    const flushPara = () => { if (para.length) { out.push(`<p>${inline(para.join(" "))}</p>`); para = []; } };
    const flushList = () => { if (list) { out.push(`<${list.tag}>${list.items.map((i) => `<li>${inline(i)}</li>`).join("")}</${list.tag}>`); list = null; } };
    for (const line of lines) {
      if (code) {
        if (/^```/.test(line)) { out.push(`<pre><code>${esc(code.join("\n"))}</code></pre>`); code = null; }
        else code.push(line);
        continue;
      }
      if (/^```/.test(line)) { flushPara(); flushList(); code = []; continue; }
      const h = line.match(/^(#{1,6})\s+(.*)/);
      const ul = line.match(/^\s*[-*]\s+(.*)/);
      const ol = line.match(/^\s*\d+[.)]\s+(.*)/);
      if (h) { flushPara(); flushList(); out.push(`<h${h[1].length < 3 ? 3 : 4}>${inline(h[2])}</h${h[1].length < 3 ? 3 : 4}>`); }
      else if (ul || ol) {
        flushPara();
        const tag = ul ? "ul" : "ol";
        if (!list || list.tag !== tag) { flushList(); list = { tag, items: [] }; }
        list.items.push((ul || ol)[1]);
      } else if (!line.trim()) { flushPara(); flushList(); }
      else { flushList(); para.push(line.trim()); }
    }
    if (code) out.push(`<pre><code>${esc(code.join("\n"))}</code></pre>`);
    flushPara(); flushList();
    return out.join("");
  }

  // Re-render streaming markdown at most once per frame per target.
  const dirty = new Set();
  let rafPending = false;
  function scheduleRender(target) {
    dirty.add(target);
    if (rafPending) return;
    rafPending = true;
    requestAnimationFrame(() => {
      rafPending = false;
      for (const t of dirty) {
        const stick = t.scroller && t.scroller.scrollHeight - t.scroller.scrollTop - t.scroller.clientHeight < 40;
        t.body.innerHTML = markdown(t.buf);
        if (stick) t.scroller.scrollTop = t.scroller.scrollHeight;
      }
      dirty.clear();
    });
  }

  // ------------------------------------------------------------- JSON Patch
  const unescapePtr = (s) => s.replace(/~1/g, "/").replace(/~0/g, "~");
  function applyPatch(doc, ops) {
    let root = structuredClone(doc);
    for (const op of ops) {
      const parts = op.path.split("/").slice(1).map(unescapePtr);
      if (!parts.length) { if (op.op === "add" || op.op === "replace") root = structuredClone(op.value); continue; }
      let parent = root;
      for (const p of parts.slice(0, -1)) parent = parent[Array.isArray(parent) ? Number(p) : p];
      const key = parts[parts.length - 1];
      const isArr = Array.isArray(parent);
      if (op.op === "add") {
        if (isArr) parent.splice(key === "-" ? parent.length : Number(key), 0, structuredClone(op.value));
        else parent[key] = structuredClone(op.value);
      } else if (op.op === "replace") {
        parent[isArr ? Number(key) : key] = structuredClone(op.value);
      } else if (op.op === "remove") {
        if (isArr) parent.splice(Number(key), 1); else delete parent[key];
      }
    }
    return root;
  }

  // ------------------------------------------------------------------ floor
  const tooltip = $("tooltip");
  function showTip(target, agent) {
    tooltip.innerHTML = `<strong>${esc(agent.emoji)} ${esc(agent.name)}</strong>${esc(divLabel.get(agent.division) || agent.division)}${agent.vibe ? `<br><em>${esc(agent.vibe)}</em>` : ""}`;
    tooltip.hidden = false;
    const r = target.getBoundingClientRect();
    const tw = tooltip.offsetWidth, th = tooltip.offsetHeight;
    let x = Math.min(Math.max(8, r.left + r.width / 2 - tw / 2), innerWidth - tw - 8);
    let y = r.top - th - 8;
    if (y < 8) y = r.bottom + 8;
    tooltip.style.left = `${x}px`;
    tooltip.style.top = `${y}px`;
  }
  const hideTip = () => { tooltip.hidden = true; };

  function drawFloor() {
    const rooms = $("rooms");
    rooms.textContent = "";
    for (const d of catalog.divisions) {
      const agents = catalog.agents.filter((a) => a.division === d.id && a.slug !== catalog.lead);
      if (!agents.length) continue;
      const room = el("div", "room");
      room.style.setProperty("--div", d.color);
      const label = el("div", "room-label");
      label.append(el("span", null, d.label), el("span", null, String(agents.length)));
      const desks = el("div", "desks");
      for (const a of agents) {
        const desk = el("button", "desk", a.emoji);
        desk.type = "button";
        desk.dataset.slug = a.slug;
        desk.setAttribute("aria-label", `${a.name}, ${d.label}`);
        desk.style.setProperty("--div", d.color);
        desk.addEventListener("mouseenter", () => showTip(desk, a));
        desk.addEventListener("focus", () => showTip(desk, a));
        desk.addEventListener("mouseleave", hideTip);
        desk.addEventListener("blur", hideTip);
        desks.append(desk);
      }
      room.append(label, desks);
      rooms.append(room);
    }
  }

  $("find").addEventListener("input", (e) => {
    const q = e.target.value.trim().toLowerCase();
    document.querySelectorAll(".desk").forEach((desk) => {
      const a = bySlug.get(desk.dataset.slug);
      const hit = q && `${a.name} ${a.description} ${a.division}`.toLowerCase().includes(q);
      desk.classList.toggle("match", Boolean(hit));
      desk.classList.toggle("dim", Boolean(q) && !hit);
    });
  });

  const deskOf = (slug) => document.querySelector(`.desk[data-slug="${CSS.escape(slug)}"]`);

  // Fly an emoji from its floor desk to its project-room seat.
  function fly(fromEl, toEl, emoji, done) {
    if (!fromEl || !toEl || reducedMotion) { done(); return; }
    const a = fromEl.getBoundingClientRect(), b = toEl.getBoundingClientRect();
    if (!a.width || !b.width) { done(); return; }
    const f = el("div", "flyer", emoji);
    f.style.left = `${a.left + a.width / 2 - 16}px`;
    f.style.top = `${a.top + a.height / 2 - 16}px`;
    document.body.append(f);
    requestAnimationFrame(() => requestAnimationFrame(() => {
      f.style.transform = `translate(${b.left + b.width / 2 - (a.left + a.width / 2)}px, ${b.top + b.height / 2 - (a.top + a.height / 2)}px)`;
    }));
    let finished = false;
    const end = () => { if (finished) return; finished = true; f.remove(); done(); };
    f.addEventListener("transitionend", end, { once: true });
    setTimeout(end, 1300);
  }

  // ---------------------------------------------------------- project room
  const LEAD_TEXT = {
    planning: "Reading the brief, staffing a team…",
    waiting: "Team is working",
    synthesizing: "Writing up the result…",
    done: "Delivered",
  };

  function renderRoom(prev) {
    const s = officeState;
    const phase = s.phase || "idle";
    $("phase").textContent = phase;
    $("phase").dataset.phase = phase;
    $("plan").textContent = s.plan || "";
    if (s.lead) {
      $("lead").querySelector(".lead-avatar").textContent = s.lead.emoji;
      $("lead").querySelector(".lead-name").textContent = s.lead.name;
      $("lead-status").textContent = phase === "error" ? "Something went wrong" : (LEAD_TEXT[s.lead.status] || "");
      $("lead").classList.toggle("busy", ["planning", "synthesizing"].includes(s.lead.status));
    }
    const team = s.team || [];
    const prevIds = new Set((prev?.team || []).map((m) => m.runId));
    const container = $("seats");
    if (team.length && container.querySelector(".empty")) container.textContent = "";
    team.forEach((m, i) => {
      let seat = seats.get(m.runId);
      if (!seat) seat = buildSeat(m, i, !prevIds.has(m.runId));
      seat.root.dataset.status = m.status;
    });
  }

  function buildSeat(m, index, animate) {
    const root = el("article", "seat");
    root.style.setProperty("--div", divColor.get(m.division) || "var(--accent)");
    root.dataset.status = m.status;
    const head = el("div", "seat-head");
    const avatar = el("span", "avatar", m.emoji);
    const who = el("div");
    who.append(el("div", "seat-name", m.name), el("div", "seat-div", divLabel.get(m.division) || m.division));
    head.append(avatar, who, el("span", "status-dot"));
    const task = el("div", "seat-task", m.task);
    const body = el("div", "seat-body md");
    root.append(head, task, body);
    $("seats").append(root);
    const seat = { root, body, buf: "", scroller: body };
    seats.set(m.runId, seat);

    const desk = deskOf(m.slug);
    if (animate) {
      avatar.classList.add("landing");
      setTimeout(() => fly(desk, avatar, m.emoji, () => {
        avatar.classList.remove("landing");
        desk?.classList.add("away");
      }), index * 180);
    } else desk?.classList.add("away");
    return seat;
  }

  function resetRoom() {
    seats.clear();
    textTargets.clear();
    document.querySelectorAll(".desk.away").forEach((d) => d.classList.remove("away"));
    $("seats").textContent = "";
    $("plan").textContent = "";
  }

  // ----------------------------------------------------------------- thread
  const thread = $("thread");
  const stickThread = () => { thread.scrollTop = thread.scrollHeight; };
  function addMsg(kind, text, who) {
    thread.querySelector(".hello")?.remove();
    const m = el("div", `msg ${kind}`);
    if (who) m.append(el("div", "who", who));
    if (text != null) m.append(el("div", null, text));
    thread.append(m);
    stickThread();
    return m;
  }

  // ------------------------------------------------------------- event log
  const log = $("event-log");
  function logEvent(ev) {
    eventCount++;
    $("event-count").textContent = String(eventCount);
    if (ev.type === "TEXT_MESSAGE_CONTENT") {
      // Collapse consecutive content deltas for the same message into one row.
      const last = log.lastElementChild;
      if (last && last.dataset.mid === ev.messageId) {
        last.dataset.n = String(Number(last.dataset.n) + 1);
        last.querySelector(".d").textContent = `${ev.messageId} ×${last.dataset.n}`;
        return;
      }
    }
    const li = el("li");
    const detail = ev.type === "TEXT_MESSAGE_CONTENT" ? `${ev.messageId} ×1`
      : ev.type === "STATE_DELTA" ? ev.delta.map((o) => `${o.op} ${o.path}`).join(", ")
      : ev.name || ev.stepName || ev.toolCallName || ev.message || ev.subagentRunId || ev.runId || "";
    if (ev.type === "TEXT_MESSAGE_CONTENT") { li.dataset.mid = ev.messageId; li.dataset.n = "1"; }
    li.append(el("span", "t", ev.type), el("span", "d", detail));
    log.append(li);
    while (log.children.length > 300) log.firstElementChild.remove();
    log.scrollTop = log.scrollHeight;
  }

  // ------------------------------------------------------------ AG-UI events
  let finalText = null;
  function handle(ev) {
    logEvent(ev);
    switch (ev.type) {
      case "RUN_STARTED":
        break;
      case "STATE_SNAPSHOT": {
        const prev = officeState;
        officeState = ev.snapshot || {};
        renderRoom(prev);
        break;
      }
      case "STATE_DELTA": {
        const prev = officeState;
        officeState = applyPatch(officeState, ev.delta || []);
        renderRoom(prev);
        break;
      }
      case "TOOL_CALL_START":
        if (ev.toolCallName === "assign_team") addMsg("system", "Orchestrator is staffing a team…");
        break;
      case "TOOL_CALL_RESULT":
        addMsg("system", ev.content);
        break;
      case "SUBAGENT_ERROR": {
        const seat = seats.get(ev.subagentRunId);
        if (seat) seat.root.append(el("div", "seat-error", ev.message));
        break;
      }
      case "TEXT_MESSAGE_START": {
        if (ev.subagentRunId) {
          const seat = seats.get(ev.subagentRunId);
          if (seat) textTargets.set(ev.messageId, seat);
        } else {
          const m = addMsg("assistant", null, ev.name || "Office");
          const body = el("div", "md");
          m.append(body);
          const t = { body, buf: "", scroller: thread, final: true };
          textTargets.set(ev.messageId, t);
          finalText = t;
        }
        break;
      }
      case "TEXT_MESSAGE_CONTENT": {
        const t = textTargets.get(ev.messageId);
        if (t) { t.buf += ev.delta; scheduleRender(t); }
        break;
      }
      case "TEXT_MESSAGE_END": {
        const t = textTargets.get(ev.messageId);
        if (t?.final) messages.push({ id: ev.messageId, role: "assistant", content: t.buf });
        break;
      }
      case "RUN_ERROR":
        addMsg("error", ev.message || "The run failed.");
        break;
      case "RUN_FINISHED":
        break;
    }
  }

  // Parse an SSE byte stream into AG-UI events.
  async function* sse(response) {
    const reader = response.body.getReader();
    const decoder = new TextDecoder();
    let buf = "";
    for (;;) {
      const { value, done } = await reader.read();
      if (done) break;
      buf += decoder.decode(value, { stream: true }).replace(/\r\n/g, "\n");
      let idx;
      while ((idx = buf.indexOf("\n\n")) !== -1) {
        const chunk = buf.slice(0, idx);
        buf = buf.slice(idx + 2);
        const data = chunk.split("\n").filter((l) => l.startsWith("data:")).map((l) => l.slice(5).replace(/^ /, "")).join("\n");
        if (data) yield JSON.parse(data);
      }
    }
  }

  async function runOffice(brief) {
    running = true;
    $("send").disabled = true;
    resetRoom();
    finalText = null;
    const userMsg = { id: uid("msg"), role: "user", content: brief };
    messages.push(userMsg);
    addMsg("user", brief);

    const input = {
      threadId, runId: uid("run"), state: {}, messages, tools: [], context: [], forwardedProps: {},
    };
    try {
      const res = await fetch("/agent", {
        method: "POST",
        headers: { "Content-Type": "application/json", Accept: "text/event-stream" },
        body: JSON.stringify(input),
      });
      if (!res.ok || !res.body) throw new Error(`Server returned ${res.status}`);
      for await (const ev of sse(res)) handle(ev);
    } catch (err) {
      addMsg("error", `Connection problem: ${err.message}`);
    } finally {
      running = false;
      $("send").disabled = false;
      $("input").focus();
    }
  }

  // --------------------------------------------------------------- composer
  const input = $("input");
  $("composer").addEventListener("submit", (e) => {
    e.preventDefault();
    const brief = input.value.trim();
    if (!brief || running) return;
    input.value = "";
    runOffice(brief);
  });
  input.addEventListener("keydown", (e) => {
    if (e.key === "Enter" && !e.shiftKey && !e.isComposing) {
      e.preventDefault();
      $("composer").requestSubmit();
    }
  });
  thread.addEventListener("click", (e) => {
    const chip = e.target.closest(".chip");
    if (chip && !running) runOffice(chip.textContent.trim());
  });

  // ------------------------------------------------------------------- boot
  async function boot() {
    try {
      const [status, cat] = await Promise.all([
        fetch("/api/status").then((r) => r.json()),
        fetch("/api/catalog").then((r) => r.json()),
      ]);
      catalog = cat;
      bySlug = new Map(cat.agents.map((a) => [a.slug, a]));
      divColor = new Map(cat.divisions.map((d) => [d.id, d.color]));
      divLabel = new Map(cat.divisions.map((d) => [d.id, d.label]));
      $("headcount").textContent = String(cat.agents.length);
      const badge = $("mode");
      badge.dataset.mode = status.mode;
      badge.textContent = status.mode === "live" ? `Live · ${status.model}` : "Demo mode";
      badge.title = status.mode === "live"
        ? "Agents run on the Anthropic API"
        : "No Anthropic credentials found: team picks are keyword matches and desk notes are quoted from persona files.";
      drawFloor();
      // ?brief=... starts a run on load (handy for demo links).
      const preset = new URLSearchParams(location.search).get("brief");
      if (preset) runOffice(preset);
    } catch (err) {
      $("mode").textContent = "offline";
      addMsg("error", `Couldn't reach the office server: ${err.message}`);
    }
  }
  boot();
})();
