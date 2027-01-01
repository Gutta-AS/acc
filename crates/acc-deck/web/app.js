// acc-deck frontend — speaks acc_sync::protocol::{ClientMsg, ServerMsg} over WebSocket.
(() => {
  "use strict";

  const state = {
    meta: { default_cwd: ".", harnesses: [], flow_presets: [] },
    sync: { hosts: {}, sessions: {}, flows: {}, ops: {} },
    seq: 0,
    ws: null,
    connected: false,
    activeTab: "sessions",
    selectedSessionKey: null,
    selectedFlowId: null,
    selectedPresetId: "demo-shell-swarm",
    races: [],
    selectedRaceId: null,
    competitors: [
      { harness: "claude", model: "" },
      { harness: "codex", model: "" },
    ],
    opCounter: 1,
  };

  const $ = (id) => document.getElementById(id);

  function nextOpId(prefix) {
    return `deck-${prefix}-${Date.now().toString(36)}-${state.opCounter++}`;
  }

  function showToast(msg) {
    const el = $("toast");
    el.textContent = msg;
    el.hidden = false;
    clearTimeout(showToast._timer);
    showToast._timer = setTimeout(() => {
      el.hidden = true;
    }, 3200);
  }

  function sessionKey(hostId, sessionId) {
    return `${hostId}/${sessionId}`;
  }

  function escapeHtml(str) {
    return String(str ?? "")
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;");
  }

  // ---- acc-sync Patch reducer (mirrors crates/acc-sync/src/patch.rs) -------
  function applyPatch(sync, p) {
    switch (p.op) {
      case "host_upsert": {
        const host = p.id ? p : p[0] || p;
        // Tagged enum HostUpsert(HostRecord) serializes as { op: "host_upsert", ...HostRecord }
        const rec = { ...host };
        delete rec.op;
        sync.hosts[rec.id] = rec;
        break;
      }
      case "host_connection": {
        const h = sync.hosts[p.host_id];
        if (h) {
          h.connection = p.connection;
          if (p.at_ms != null) h.last_sync_ms = p.at_ms;
        }
        break;
      }
      case "host_harnesses": {
        const h = sync.hosts[p.host_id];
        if (h) h.harnesses = p.harnesses || [];
        break;
      }
      case "host_accounts": {
        const h = sync.hosts[p.host_id];
        if (h) h.accounts = p.accounts || [];
        break;
      }
      case "host_remove": {
        delete sync.hosts[p.host_id];
        for (const k of Object.keys(sync.sessions)) {
          if (sync.sessions[k].summary.host_id === p.host_id) delete sync.sessions[k];
        }
        for (const k of Object.keys(sync.flows)) {
          if (sync.flows[k].host_id === p.host_id) delete sync.flows[k];
        }
        break;
      }
      case "session_upsert": {
        const summary = { ...p };
        delete summary.op;
        const key = sessionKey(summary.host_id, summary.id);
        if (sync.sessions[key]) {
          sync.sessions[key].summary = summary;
        } else {
          sync.sessions[key] = {
            summary,
            state: null,
            progress: { activity: { turns: 0, items_completed: 0, items_failed: 0 } },
            usage: {},
            quota: null,
            items: [],
            permissions: [],
          };
        }
        break;
      }
      case "session_status": {
        const s = sync.sessions[sessionKey(p.host_id, p.session_id)];
        if (s) {
          s.summary.detached_status = p.detached_status;
          s.summary.offset = p.offset;
          if (p.modified_secs != null) s.summary.modified_secs = p.modified_secs;
        }
        break;
      }
      case "session_state": {
        const s = sync.sessions[sessionKey(p.host_id, p.session_id)];
        if (s) s.state = p.state ?? null;
        break;
      }
      case "session_progress": {
        const s = sync.sessions[sessionKey(p.host_id, p.session_id)];
        if (s) s.progress = p.progress;
        break;
      }
      case "session_usage": {
        const s = sync.sessions[sessionKey(p.host_id, p.session_id)];
        if (s) s.usage = p.usage;
        break;
      }
      case "session_quota": {
        const s = sync.sessions[sessionKey(p.host_id, p.session_id)];
        if (s) s.quota = p.quota ?? null;
        break;
      }
      case "session_title": {
        const s = sync.sessions[sessionKey(p.host_id, p.session_id)];
        if (s) s.summary.title = p.title;
        break;
      }
      case "session_model": {
        const s = sync.sessions[sessionKey(p.host_id, p.session_id)];
        if (s) s.summary.model = p.model ?? null;
        break;
      }
      case "session_remove": {
        const key = sessionKey(p.host_id, p.session_id);
        delete sync.sessions[key];
        if (state.selectedSessionKey === key) state.selectedSessionKey = null;
        break;
      }
      case "item_upsert": {
        const s = sync.sessions[sessionKey(p.host_id, p.session_id)];
        if (s) {
          s.items = s.items || [];
          const idx = s.items.findIndex((i) => i.id === p.item.id);
          if (idx >= 0) s.items[idx] = p.item;
          else s.items.push(p.item);
        }
        break;
      }
      case "item_append_delta": {
        const s = sync.sessions[sessionKey(p.host_id, p.session_id)];
        if (s) {
          s.items = s.items || [];
          const it = s.items.find((i) => i.id === p.item_id);
          if (it) it.text = (it.text || "") + (p.delta || "");
        }
        break;
      }
      case "permission_upsert": {
        const s = sync.sessions[sessionKey(p.host_id, p.session_id)];
        if (s) {
          s.permissions = s.permissions || [];
          const idx = s.permissions.findIndex((x) => x.request_id === p.permission.request_id);
          if (idx >= 0) s.permissions[idx] = p.permission;
          else s.permissions.push(p.permission);
        }
        break;
      }
      case "permission_resolve": {
        const s = sync.sessions[sessionKey(p.host_id, p.session_id)];
        if (s) s.permissions = (s.permissions || []).filter((x) => x.request_id !== p.request_id);
        break;
      }
      case "flow_upsert": {
        const f = { traces: [], pending_gates: [], ...p };
        delete f.op;
        sync.flows[f.run_id] = f;
        if (!state.selectedFlowId) state.selectedFlowId = f.run_id;
        break;
      }
      case "flow_gate_open": {
        const f = sync.flows[p.run_id];
        if (f) {
          f.pending_gates = f.pending_gates || [];
          const idx = f.pending_gates.findIndex((g) => g.task_id === p.gate.task_id);
          if (idx >= 0) f.pending_gates[idx] = p.gate;
          else f.pending_gates.push(p.gate);
        }
        break;
      }
      case "flow_gate_resolve": {
        const f = sync.flows[p.run_id];
        if (f && f.pending_gates) {
          f.pending_gates = f.pending_gates.filter((g) => g.task_id !== p.task_id);
        }
        break;
      }
      case "flow_remove": {
        delete sync.flows[p.run_id];
        if (state.selectedFlowId === p.run_id) state.selectedFlowId = null;
        break;
      }
      case "op_upsert": {
        const op = { ...p };
        delete op.op;
        sync.ops[op.op_id] = op;
        break;
      }
      case "op_remove": {
        delete sync.ops[p.op_id];
        break;
      }
    }
  }

  // ---- WebSocket connection (acc-sync ClientMsg/ServerMsg) -----------------
  function connectWs() {
    const proto = location.protocol === "https:" ? "wss:" : "ws:";
    const ws = new WebSocket(`${proto}//${location.host}/ws`);
    state.ws = ws;
    setWsUi("connecting", "dot-warn");

    ws.addEventListener("open", () => {
      state.connected = true;
      setWsUi("live", "dot-ok");
      ws.send(
        JSON.stringify({
          type: "subscribe",
          cursor: state.seq,
          filter: { include_items: true },
        })
      );
    });

    ws.addEventListener("message", (ev) => {
      let msg;
      try {
        msg = JSON.parse(ev.data);
      } catch {
        return;
      }
      if (msg.type === "snapshot") {
        state.seq = msg.seq || 0;
        const sessions = {};
        for (const [k, v] of Object.entries(msg.state.sessions || {})) {
          sessions[k] = { items: [], permissions: [], usage: {}, ...v };
        }
        const flows = {};
        for (const [k, v] of Object.entries(msg.state.flows || {})) {
          flows[k] = { traces: [], pending_gates: [], ...v };
        }
        state.sync = {
          hosts: msg.state.hosts || {},
          sessions,
          flows,
          ops: msg.state.ops || {},
        };
        renderAll();
      } else if (msg.type === "delta") {
        if ((msg.seq || 0) > state.seq) {
          for (const patch of msg.patches || []) {
            applyPatch(state.sync, patch);
          }
          state.seq = msg.seq;
          renderAll();
        }
      } else if (msg.type === "up_to_date") {
        state.seq = msg.seq || state.seq;
        renderSyncHeader();
      } else if (msg.type === "error") {
        showToast(msg.message || "Sync error");
      }
    });

    ws.addEventListener("close", () => {
      state.connected = false;
      setWsUi("reconnecting", "dot-danger");
      setTimeout(connectWs, 1500);
    });
  }

  function setWsUi(label, dotClass) {
    $("ws-label").textContent = label;
    $("ws-dot").className = `dot ${dotClass}`;
  }

  function dispatchMutation(prefix, mutation) {
    if (!state.ws || state.ws.readyState !== WebSocket.OPEN) {
      showToast("Not connected to acc-sync");
      return;
    }
    const op_id = nextOpId(prefix);
    state.ws.send(JSON.stringify({ type: "dispatch", op_id, mutation }));
    return op_id;
  }

  // ---- Derived attention inbox ---------------------------------------------
  function collectAttention() {
    const out = [];
    for (const s of Object.values(state.sync.sessions)) {
      for (const perm of s.permissions || []) {
        out.push({
          kind: "permission",
          host_id: s.summary.host_id,
          session_id: s.summary.id,
          permission: perm,
        });
      }
    }
    for (const f of Object.values(state.sync.flows)) {
      for (const gate of f.pending_gates || []) {
        out.push({
          kind: "gate",
          host_id: f.host_id,
          run_id: f.run_id,
          workflow_name: f.workflow_name,
          gate,
        });
      }
    }
    return out;
  }

  // ---- Rendering -----------------------------------------------------------
  function renderAll() {
    renderSyncHeader();
    populateHostSelects();
    renderHosts();
    renderAttention();
    renderSessionsList();
    renderSessionDetail();
    renderFlowsList();
    renderFlowDetail();
  }

  function renderSyncHeader() {
    $("seq-label").textContent = `seq ${state.seq}`;
    const attn = collectAttention();
    const attnBadge = $("attention-badge");
    attnBadge.textContent = String(attn.length);
    attnBadge.hidden = attn.length === 0;

    const flowCount = Object.keys(state.sync.flows).length;
    const flBadge = $("flows-badge");
    flBadge.textContent = String(flowCount);
    flBadge.hidden = flowCount === 0;

    const arBadge = $("arena-badge");
    arBadge.textContent = String(state.races.length);
    arBadge.hidden = state.races.length === 0;
  }

  function populateHostSelects() {
    const hostIds = Object.keys(state.sync.hosts);
    if (hostIds.length === 0) hostIds.push("local");
    for (const selId of ["ns-host", "fl-host", "ar-host"]) {
      const sel = $(selId);
      const prev = sel.value || hostIds[0];
      sel.innerHTML = hostIds
        .map((id) => {
          const label = state.sync.hosts[id]?.label || id;
          return `<option value="${escapeHtml(id)}">${escapeHtml(label)}</option>`;
        })
        .join("");
      if (hostIds.includes(prev)) sel.value = prev;
    }
  }

  function renderHosts() {
    const hosts = Object.values(state.sync.hosts);
    $("host-count").textContent = String(hosts.length);
    const el = $("hosts-list");
    if (hosts.length === 0) {
      el.innerHTML = `<div class="muted">Connecting to hosts...</div>`;
      return;
    }
    el.innerHTML = hosts
      .map((h) => {
        const st = h.connection?.status || "disconnected";
        const dot =
          st === "connected" ? "dot-ok" : st === "connecting" || st === "reconnecting" ? "dot-warn" : "dot-danger";
        const signedIn = (h.accounts || []).filter((a) => a.state?.state === "signed_in").length;
        const chips = (h.harnesses || [])
          .map((x) => `<span class="chip">${escapeHtml(x.harness)}</span>`)
          .join("");
        return `
          <div class="host-item">
            <div class="host-head">
              <span class="host-name"><span class="dot ${dot}"></span>${escapeHtml(h.label)}</span>
              <span class="mono muted">${escapeHtml(st)}</span>
            </div>
            <div class="mono muted">${escapeHtml(h.dest)} · ${signedIn} signed in</div>
            ${chips ? `<div class="chip-row">${chips}</div>` : ""}
          </div>
        `;
      })
      .join("");
  }

  function renderAttention() {
    const items = collectAttention();
    $("inbox-count").textContent = String(items.length);
    const el = $("attention-list");
    if (items.length === 0) {
      el.innerHTML = `<div class="muted">All clear — no pending approvals or gates.</div>`;
      return;
    }
    el.innerHTML = items
      .map((item, idx) => {
        if (item.kind === "gate") {
          return `
            <div class="attention-item" data-attn-idx="${idx}">
              <div class="attention-title">Gate · ${escapeHtml(item.workflow_name || item.run_id)} (${escapeHtml(item.gate.step_id)})</div>
              <div class="attention-body">${escapeHtml(item.gate.prompt)}</div>
              <div class="attention-actions">
                <button type="button" class="btn btn-ok btn-sm" data-gate-approve="${escapeHtml(item.run_id)}|${escapeHtml(item.gate.task_id)}">Approve</button>
                <button type="button" class="btn btn-danger btn-sm" data-gate-reject="${escapeHtml(item.run_id)}|${escapeHtml(item.gate.task_id)}">Reject</button>
              </div>
            </div>
          `;
        }
        const opts = (item.permission.options || []).slice(0, 3);
        const btns =
          opts.length > 0
            ? opts
                .map(
                  (o) =>
                    `<button type="button" class="btn btn-sm ${o.kind === "reject_once" || o.kind === "reject_always" ? "btn-danger" : "btn-ok"}" data-perm-answer="${escapeHtml(item.host_id)}|${escapeHtml(item.session_id)}|${escapeHtml(item.permission.request_id)}|${escapeHtml(o.id)}">${escapeHtml(o.label)}</button>`
                )
                .join("")
            : `<button type="button" class="btn btn-ok btn-sm" data-perm-answer="${escapeHtml(item.host_id)}|${escapeHtml(item.session_id)}|${escapeHtml(item.permission.request_id)}|allow">Allow</button>
               <button type="button" class="btn btn-danger btn-sm" data-perm-answer="${escapeHtml(item.host_id)}|${escapeHtml(item.session_id)}|${escapeHtml(item.permission.request_id)}|deny">Deny</button>`;
        return `
          <div class="attention-item">
            <div class="attention-title">Permission · ${escapeHtml(item.session_id)}</div>
            <div class="attention-body">${escapeHtml(item.permission.title)}</div>
            <div class="attention-actions">${btns}</div>
          </div>
        `;
      })
      .join("");
  }

  function renderSessionsList() {
    const sessions = Object.entries(state.sync.sessions).sort(([, a], [, b]) => {
      const am = a.summary.modified_secs || 0;
      const bm = b.summary.modified_secs || 0;
      return bm - am;
    });
    const el = $("sessions-list");
    if (sessions.length === 0) {
      el.innerHTML = `<div class="muted">No detached sessions yet.</div>`;
      return;
    }
    el.innerHTML = sessions
      .map(([key, s]) => {
        const st = s.summary.detached_status?.status || "missing";
        const dot = st === "alive" ? "dot-ok" : st === "exited" ? "dot-muted" : "dot-warn";
        const title = s.summary.title || s.summary.id;
        const selected = state.selectedSessionKey === key ? " is-selected" : "";
        return `
          <button type="button" class="list-row${selected}" data-session-key="${escapeHtml(key)}">
            <div class="list-row-top">
              <span class="list-row-title"><span class="dot ${dot}"></span> ${escapeHtml(title)}</span>
              <span class="chip">${escapeHtml(s.summary.harness)}</span>
            </div>
            <div class="list-row-sub mono">${escapeHtml(s.summary.host_id)} · ${escapeHtml(st)} · ${(s.items || []).length} items</div>
          </button>
        `;
      })
      .join("");
  }

  function renderSessionDetail() {
    const s = state.selectedSessionKey ? state.sync.sessions[state.selectedSessionKey] : null;
    $("session-empty").hidden = Boolean(s);
    $("session-detail").hidden = !s;
    if (!s) return;

    $("sd-title").textContent = s.summary.title || s.summary.id;
    const st = s.summary.detached_status?.status || "missing";
    const model = s.summary.model ? ` · ${s.summary.model}` : "";
    const wt = s.summary.worktree ? ` · wt:${s.summary.worktree}` : "";
    $("sd-meta").textContent = `${s.summary.host_id}/${s.summary.id} · ${s.summary.harness}${model}${wt} · ${st} · offset ${s.summary.offset} · ${s.summary.cwd}`;

    const u = s.usage || {};
    const cost = u.cost_usd != null ? `$${Number(u.cost_usd).toFixed(4)}` : "";
    const toks =
      u.input_tokens != null || u.output_tokens != null
        ? `in ${u.input_tokens || 0} / out ${u.output_tokens || 0}`
        : "";
    $("sd-metrics").textContent = [toks, cost].filter(Boolean).join(" · ");

    const permsEl = $("sd-permissions");
    if ((s.permissions || []).length > 0) {
      permsEl.hidden = false;
      permsEl.innerHTML = s.permissions
        .map(
          (p) => `
          <div class="attention-item">
            <div class="attention-title">${escapeHtml(p.title)}</div>
            <div class="attention-actions">
              ${(p.options || [{ id: "allow", label: "Allow" }, { id: "deny", label: "Deny" }])
                .map(
                  (o) =>
                    `<button type="button" class="btn btn-sm btn-ok" data-perm-answer="${escapeHtml(s.summary.host_id)}|${escapeHtml(s.summary.id)}|${escapeHtml(p.request_id)}|${escapeHtml(o.id)}">${escapeHtml(o.label)}</button>`
                )
                .join("")}
            </div>
          </div>
        `
        )
        .join("");
    } else {
      permsEl.hidden = true;
    }

    const prog = s.progress?.plan?.entries;
    const progEl = $("sd-progress");
    if (Array.isArray(prog) && prog.length > 0) {
      const done = prog.filter((e) => e.status === "completed").length;
      const cur = prog.find((e) => e.status === "in_progress");
      progEl.hidden = false;
      progEl.textContent = `Plan: ${done}/${prog.length}${cur ? ` — ${cur.content}` : ""}`;
    } else {
      progEl.hidden = true;
    }

    const trEl = $("sd-transcript");
    if (!s.items || s.items.length === 0) {
      trEl.innerHTML = `<div class="muted">No transcript items recorded yet.</div>`;
    } else {
      trEl.innerHTML = s.items
        .map((it) => {
          const isUser = it.kind === "user_message";
          const isAgent = it.kind === "agent_message" || it.kind === "reasoning";
          const cls = isUser ? "item-block item-user" : isAgent ? "item-block" : "item-block item-tool";
          const detailLabel = formatItemDetail(it.detail);
          const body = isAgent || isUser
            ? `<pre class="item-text">${escapeHtml(it.text || detailLabel)}</pre>`
            : `<pre class="item-code">${escapeHtml(detailLabel || it.text || "")}</pre>`;
          return `
            <article class="${cls}">
              <div class="item-head">
                <span class="mono">${escapeHtml(it.kind)}</span>
                <span class="mono">${escapeHtml(it.status)}</span>
              </div>
              ${body}
            </article>
          `;
        })
        .join("");
    }
  }

  function formatItemDetail(detail) {
    if (!detail || typeof detail !== "object") return "";
    if (detail.type === "command") return `$ ${detail.command || ""}${detail.output ? "\n" + detail.output : ""}`;
    if (detail.type === "tool") return `${detail.tool || "tool"}${detail.title ? ": " + detail.title : ""}`;
    if (detail.type === "file_change") return (detail.files || []).map((f) => f.path).join(", ");
    if (detail.type === "subagent") return detail.description || "subagent";
    return "";
  }

  // ---- Workflows rendering -------------------------------------------------
  function renderFlowPresets() {
    const el = $("flow-presets");
    el.innerHTML = state.meta.flow_presets
      .map((p) => {
        const sel = state.selectedPresetId === p.id ? " is-selected" : "";
        const tag = p.requires_api_key
          ? `<span class="pill">harness</span>`
          : `<span class="pill pill-ok">no API key</span>`;
        return `
          <button type="button" class="preset-btn${sel}" data-preset-id="${escapeHtml(p.id)}">
            <div class="preset-head">
              <span>${escapeHtml(p.name)}</span>
              ${tag}
            </div>
            <div class="preset-desc">${escapeHtml(p.description)}</div>
          </button>
        `;
      })
      .join("");
  }

  function selectPreset(id) {
    const p = state.meta.flow_presets.find((x) => x.id === id);
    if (!p) return;
    state.selectedPresetId = id;
    $("fl-yaml").value = p.yaml;
    $("fl-inputs").value = JSON.stringify(p.default_inputs || {}, null, 2);
    renderFlowPresets();
  }

  function renderFlowsList() {
    const flows = Object.values(state.sync.flows).sort((a, b) => (b.updated_at_ms || 0) - (a.updated_at_ms || 0));
    $("runs-count").textContent = String(flows.length);
    const el = $("flows-list");
    if (flows.length === 0) {
      el.innerHTML = `<div class="muted">No workflow runs yet.</div>`;
      return;
    }
    el.innerHTML = flows
      .map((f) => {
        const sel = state.selectedFlowId === f.run_id ? " is-selected" : "";
        const pillCls = flowStatusPill(f.status);
        return `
          <button type="button" class="list-row${sel}" data-flow-id="${escapeHtml(f.run_id)}">
            <div class="list-row-top">
              <span class="list-row-title">${escapeHtml(f.workflow_name)}</span>
              <span class="pill ${pillCls}">${escapeHtml(f.status)}</span>
            </div>
            <div class="list-row-sub mono">${escapeHtml(f.run_id)} · ${(f.traces || []).length} node(s)</div>
          </button>
        `;
      })
      .join("");
  }

  function flowStatusPill(status) {
    if (status === "completed") return "pill-ok";
    if (status === "waiting_for_gate") return "pill-warn";
    if (status === "failed") return "pill-danger";
    return "pill-accent";
  }

  function renderFlowDetail() {
    const f = state.selectedFlowId ? state.sync.flows[state.selectedFlowId] : null;
    $("flow-empty").hidden = Boolean(f);
    $("flow-detail").hidden = !f;
    if (!f) return;

    $("fd-title").textContent = `${f.workflow_name} (${f.run_id})`;
    $("fd-meta").textContent = `${f.host_id} · ${f.cwd}`;
    const stEl = $("fd-status");
    stEl.textContent = f.status;
    stEl.className = `pill ${flowStatusPill(f.status)}`;

    const usageParts = [];
    if (f.total_input_tokens || f.total_output_tokens) {
      usageParts.push(`in ${f.total_input_tokens} / out ${f.total_output_tokens}`);
    }
    if (f.total_cost_usd > 0) usageParts.push(`$${Number(f.total_cost_usd).toFixed(4)}`);
    $("fd-usage").textContent = usageParts.join(" · ");

    const gatesEl = $("fd-gates");
    if ((f.pending_gates || []).length > 0) {
      gatesEl.hidden = false;
      gatesEl.innerHTML = f.pending_gates
        .map(
          (g) => `
          <div class="attention-item">
            <div class="attention-title">Gate waiting: ${escapeHtml(g.step_id)} (${escapeHtml(g.instance_id)})</div>
            <div class="attention-body">${escapeHtml(g.prompt)}</div>
            <div class="attention-actions">
              <button type="button" class="btn btn-ok btn-sm" data-gate-approve="${escapeHtml(f.run_id)}|${escapeHtml(g.task_id)}">Approve &amp; continue</button>
              <button type="button" class="btn btn-danger btn-sm" data-gate-reject="${escapeHtml(f.run_id)}|${escapeHtml(g.task_id)}">Reject</button>
            </div>
          </div>
        `
        )
        .join("");
    } else {
      gatesEl.hidden = true;
    }

    const errEl = $("fd-error");
    errEl.hidden = !f.error;
    if (f.error) errEl.textContent = f.error;

    $("fd-traces").innerHTML = (f.traces || [])
      .map((tr) => {
        const st = tr.status?.state || "pending";
        const pillCls =
          st === "completed"
            ? "pill-ok"
            : st === "waiting_gate"
              ? "pill-warn"
              : st === "failed"
                ? "pill-danger"
                : st === "running" || st === "merging"
                  ? "pill-accent"
                  : "";
        const wt = tr.output?.worktree ? `[${tr.output.worktree.branch}] ` : "";
        const text = tr.status?.error || tr.output?.text || "";
        return `
          <tr>
            <td><span class="chip">${escapeHtml(tr.kind)}</span></td>
            <td class="mono">${escapeHtml(tr.instance_id)}</td>
            <td><span class="pill ${pillCls}">${escapeHtml(st)}</span></td>
            <td class="mono">${tr.attempts || 1}</td>
            <td class="trace-output">${escapeHtml(wt + text.slice(0, 320))}</td>
          </tr>
        `;
      })
      .join("");
  }

  // ---- Arena rendering -----------------------------------------------------
  function renderCompetitorInputs() {
    const el = $("ar-competitors");
    const opts = state.meta.harnesses
      .map((h) => `<option value="${escapeHtml(h.slug)}">${escapeHtml(h.slug)}</option>`)
      .join("");
    el.innerHTML = state.competitors
      .map(
        (c, i) => `
        <div class="comp-row" data-comp-idx="${i}">
          <select class="comp-harness" data-comp-idx="${i}">${opts}</select>
          <input class="comp-model" data-comp-idx="${i}" type="text" value="${escapeHtml(c.model)}" placeholder="model (optional)" />
          <button type="button" class="btn btn-subtle btn-sm comp-del" data-comp-idx="${i}" title="Remove">&times;</button>
        </div>
      `
      )
      .join("");
    el.querySelectorAll(".comp-harness").forEach((sel) => {
      const idx = Number(sel.dataset.compIdx);
      sel.value = state.competitors[idx].harness;
    });
  }

  async function pollRaces() {
    try {
      const res = await fetch("/api/races");
      if (!res.ok) return;
      state.races = await res.json();
      if (!state.selectedRaceId && state.races.length > 0) {
        state.selectedRaceId = state.races[0].id;
      }
      renderSyncHeader();
      renderRacesList();
      renderArenaDetail();
    } catch {
      // ignore transient errors
    }
  }

  function renderRacesList() {
    $("races-count").textContent = String(state.races.length);
    const el = $("races-list");
    if (state.races.length === 0) {
      el.innerHTML = `<div class="muted">No arena races launched yet.</div>`;
      return;
    }
    el.innerHTML = state.races
      .map((r) => {
        const sel = state.selectedRaceId === r.id ? " is-selected" : "";
        const mode = r.blind && !r.revealed ? "BLIND" : "REVEALED";
        return `
          <button type="button" class="list-row${sel}" data-race-id="${escapeHtml(r.id)}">
            <div class="list-row-top">
              <span class="list-row-title">${escapeHtml(r.id)}</span>
              <span class="pill ${r.blind && !r.revealed ? "pill-warn" : "pill-ok"}">${mode}</span>
            </div>
            <div class="list-row-sub">${escapeHtml(r.prompt)}</div>
          </button>
        `;
      })
      .join("");
  }

  function formatDiffHtml(text) {
    if (!text) return `<span class="muted">No file changes captured.</span>`;
    return text
      .split("\n")
      .slice(0, 200)
      .map((line) => {
        const esc = escapeHtml(line);
        if (line.startsWith("+") && !line.startsWith("+++")) return `<span class="diff-add">${esc}</span>`;
        if (line.startsWith("-") && !line.startsWith("---")) return `<span class="diff-del">${esc}</span>`;
        if (line.startsWith("@@")) return `<span class="diff-hunk">${esc}</span>`;
        return esc;
      })
      .join("\n");
  }

  function renderArenaDetail() {
    const r = state.races.find((x) => x.id === state.selectedRaceId);
    $("arena-empty").hidden = Boolean(r);
    $("arena-detail").hidden = !r;
    if (!r) return;

    $("ad-title").textContent = `${r.id} (${r.blind && !r.revealed ? "Blind" : "Revealed"})`;
    $("ad-meta").textContent = `${r.host_id} · ${r.cwd}${r.verify_cmd ? ` · verify: ${r.verify_cmd}` : ""}`;
    $("ad-prompt").textContent = r.prompt;
    $("ad-reveal").hidden = !(r.blind && !r.revealed);

    $("ad-candidates").innerHTML = (r.candidates || [])
      .map((c) => {
        const picked = r.picked_id && (r.picked_id === c.id || r.picked_id === c.selector);
        const heading =
          r.blind && !r.revealed
            ? c.blind_label
            : `${c.blind_label} — ${c.harness}${c.resolved_model || c.requested_model ? `:${c.resolved_model || c.requested_model}` : ""}`;
        const stPill =
          c.status === "done"
            ? "pill-ok"
            : c.status === "running"
              ? "pill-accent"
              : c.status === "queued"
                ? ""
                : "pill-danger";
        const ver = c.verify
          ? `<span class="pill ${c.verify.passed ? "pill-ok" : "pill-danger"}">verify ${c.verify.passed ? "PASS" : "FAIL"}</span>`
          : "";
        const stats = `${c.diff_files || 0}f +${c.diff_added || 0}/-${c.diff_removed || 0}`;
        const revealedMeta =
          !r.blind || r.revealed
            ? `<div class="mono muted">${c.wall_clock_ms ? `${(c.wall_clock_ms / 1000).toFixed(1)}s` : ""}${c.usage?.cost_usd != null ? ` · $${Number(c.usage.cost_usd).toFixed(4)}` : ""}</div>`
            : "";
        return `
          <article class="cand-panel${picked ? " is-picked" : ""}">
            <div class="cand-head">
              <strong>${escapeHtml(heading)}</strong>
              <div class="detail-actions">
                <span class="pill ${stPill}">${escapeHtml(c.status)}</span>
                ${ver}
                <span class="mono muted">${stats}</span>
              </div>
            </div>
            <div class="cand-body">
              ${revealedMeta}
              ${c.error ? `<div class="inline-error">${escapeHtml(c.error)}</div>` : ""}
              ${c.response_text ? `<pre class="item-text">${escapeHtml(c.response_text.slice(0, 600))}</pre>` : ""}
              <pre class="diff-view">${formatDiffHtml(c.diff_text)}</pre>
            </div>
            <div class="cand-footer">
              <button type="button" class="btn btn-subtle btn-sm" data-arena-pick="${escapeHtml(r.id)}|${escapeHtml(c.selector)}|false">Pick winner</button>
              ${c.has_worktree ? `<button type="button" class="btn btn-primary btn-sm" data-arena-pick="${escapeHtml(r.id)}|${escapeHtml(c.selector)}|true">Pick &amp; squash merge</button>` : ""}
              ${picked ? `<span class="pill pill-ok">Winner${r.merged ? " (merged)" : ""}</span>` : ""}
            </div>
          </article>
        `;
      })
      .join("");
  }

  // ---- Events & actions ----------------------------------------------------
  function switchTab(tab) {
    state.activeTab = tab;
    document.querySelectorAll(".tab").forEach((btn) => {
      const active = btn.dataset.tab === tab;
      btn.classList.toggle("is-active", active);
      btn.setAttribute("aria-selected", String(active));
    });
    for (const id of ["sessions", "workflows", "arena"]) {
      $(`view-${id}`).hidden = id !== tab;
    }
    if (tab === "arena") pollRaces();
  }

  async function runDemoFlow() {
    switchTab("workflows");
    selectPreset("demo-shell-swarm");
    await startFlow({
      host_id: $("fl-host").value || "local",
      cwd: $("fl-cwd").value || state.meta.default_cwd,
      preset: "demo-shell-swarm",
      inputs: { label: "acc-demo" },
      auto_approve_gates: false,
    });
  }

  async function startFlow(payload) {
    $("fl-error").hidden = true;
    try {
      const res = await fetch("/api/flows/run", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload),
      });
      if (!res.ok) {
        const msg = await res.text();
        $("fl-error").textContent = msg;
        $("fl-error").hidden = false;
        return;
      }
      const data = await res.json();
      state.selectedFlowId = data.run_id;
      showToast(`Started workflow ${data.workflow_name} (${data.run_id})`);
      renderAll();
    } catch (e) {
      $("fl-error").textContent = String(e);
      $("fl-error").hidden = false;
    }
  }

  function bindEvents() {
    document.querySelectorAll(".tab").forEach((btn) => {
      btn.addEventListener("click", () => switchTab(btn.dataset.tab));
    });

    $("refresh-hosts-btn").addEventListener("click", () => {
      const hostIds = Object.keys(state.sync.hosts);
      for (const host_id of hostIds.length ? hostIds : ["local"]) {
        dispatchMutation("refresh", { kind: "refresh_host", host_id });
      }
      showToast("Sync refresh dispatched");
    });

    $("toggle-new-session").addEventListener("click", () => {
      $("new-session-form").hidden = !$("new-session-form").hidden;
    });
    $("cancel-new-session").addEventListener("click", () => {
      $("new-session-form").hidden = true;
    });
    $("empty-new-session").addEventListener("click", () => {
      $("new-session-form").hidden = false;
      $("ns-prompt").focus();
    });
    $("empty-run-demo").addEventListener("click", runDemoFlow);
    $("quick-demo-flow").addEventListener("click", runDemoFlow);

    $("new-session-form").addEventListener("submit", (e) => {
      e.preventDefault();
      const host_id = $("ns-host").value || "local";
      const harness = $("ns-harness").value;
      const cwd = $("ns-cwd").value.trim();
      const model = $("ns-model").value.trim() || null;
      const permission = $("ns-permission").value.trim() || null;
      const prompt = $("ns-prompt").value.trim() || null;
      const session_id = `deck-${harness}-${Date.now().toString(36)}`;
      dispatchMutation("launch", {
        kind: "launch_session",
        host_id,
        session_id,
        request: { harness, cwd, model, permission, prompt },
      });
      state.selectedSessionKey = sessionKey(host_id, session_id);
      $("new-session-form").hidden = true;
      $("ns-prompt").value = "";
      showToast(`Launching ${harness} session ${session_id}`);
    });

    $("prompt-form").addEventListener("submit", (e) => {
      e.preventDefault();
      sendCurrentPrompt();
    });
    $("prompt-input").addEventListener("keydown", (e) => {
      if (e.key === "Enter" && !e.shiftKey) {
        e.preventDefault();
        sendCurrentPrompt();
      }
    });

    function sendCurrentPrompt() {
      const s = state.selectedSessionKey ? state.sync.sessions[state.selectedSessionKey] : null;
      const text = $("prompt-input").value.trim();
      if (!s || !text) return;
      dispatchMutation("prompt", {
        kind: "send_command",
        host_id: s.summary.host_id,
        session_id: s.summary.id,
        command: { type: "prompt", text, attachments: [], synthetic: false },
      });
      $("prompt-input").value = "";
    }

    $("sd-interrupt").addEventListener("click", () => {
      const s = state.selectedSessionKey ? state.sync.sessions[state.selectedSessionKey] : null;
      if (!s) return;
      dispatchMutation("int", {
        kind: "send_command",
        host_id: s.summary.host_id,
        session_id: s.summary.id,
        command: { type: "interrupt" },
      });
    });
    $("sd-stop").addEventListener("click", () => {
      const s = state.selectedSessionKey ? state.sync.sessions[state.selectedSessionKey] : null;
      if (!s) return;
      dispatchMutation("stop", { kind: "stop_session", host_id: s.summary.host_id, session_id: s.summary.id });
    });
    $("sd-revive").addEventListener("click", () => {
      const s = state.selectedSessionKey ? state.sync.sessions[state.selectedSessionKey] : null;
      if (!s) return;
      dispatchMutation("revive", { kind: "revive_session", host_id: s.summary.host_id, session_id: s.summary.id });
    });
    $("sd-remove").addEventListener("click", () => {
      const s = state.selectedSessionKey ? state.sync.sessions[state.selectedSessionKey] : null;
      if (!s) return;
      dispatchMutation("rm", { kind: "remove_session", host_id: s.summary.host_id, session_id: s.summary.id });
    });

    $("flow-run-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      let inputs = {};
      try {
        inputs = JSON.parse($("fl-inputs").value || "{}");
      } catch (err) {
        $("fl-error").textContent = `Invalid inputs JSON: ${err.message}`;
        $("fl-error").hidden = false;
        return;
      }
      await startFlow({
        host_id: $("fl-host").value || "local",
        cwd: $("fl-cwd").value.trim(),
        preset: state.selectedPresetId,
        yaml: $("fl-yaml").value.trim() || null,
        inputs,
        auto_approve_gates: $("fl-auto-approve").checked,
      });
    });

    $("ar-add-comp").addEventListener("click", () => {
      state.competitors.push({ harness: state.meta.harnesses[0]?.slug || "claude", model: "" });
      renderCompetitorInputs();
    });

    $("ar-competitors").addEventListener("change", (e) => {
      const idx = Number(e.target.dataset.compIdx);
      if (Number.isNaN(idx)) return;
      if (e.target.classList.contains("comp-harness")) state.competitors[idx].harness = e.target.value;
      if (e.target.classList.contains("comp-model")) state.competitors[idx].model = e.target.value;
    });

    $("ar-competitors").addEventListener("input", (e) => {
      if (e.target.classList.contains("comp-model")) {
        state.competitors[Number(e.target.dataset.compIdx)].model = e.target.value;
      }
    });

    $("ar-competitors").addEventListener("click", (e) => {
      if (e.target.classList.contains("comp-del") && state.competitors.length > 1) {
        state.competitors.splice(Number(e.target.dataset.compIdx), 1);
        renderCompetitorInputs();
      }
    });

    $("arena-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      $("ar-error").hidden = true;
      try {
        const res = await fetch("/api/races/run", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            host_id: $("ar-host").value || "local",
            cwd: $("ar-cwd").value.trim(),
            prompt: $("ar-prompt").value.trim(),
            verify_cmd: $("ar-verify").value.trim() || null,
            blind: $("ar-blind").checked,
            use_worktree: $("ar-worktree").checked,
            competitors: state.competitors.map((c) => ({
              harness: c.harness,
              model: c.model.trim() || null,
            })),
          }),
        });
        if (!res.ok) {
          $("ar-error").textContent = await res.text();
          $("ar-error").hidden = false;
          return;
        }
        const created = await res.json();
        state.selectedRaceId = created.id;
        showToast(`Arena ${created.id} started`);
        await pollRaces();
      } catch (err) {
        $("ar-error").textContent = String(err);
        $("ar-error").hidden = false;
      }
    });

    $("ad-reveal").addEventListener("click", async () => {
      if (!state.selectedRaceId) return;
      const res = await fetch(`/api/races/${encodeURIComponent(state.selectedRaceId)}/reveal`, {
        method: "POST",
      });
      if (res.ok) {
        showToast("Identities revealed");
        await pollRaces();
      }
    });

    // Global delegated clicks for dynamic lists, permissions, gates, presets, arena picks
    document.addEventListener("click", async (e) => {
      const sessBtn = e.target.closest("[data-session-key]");
      if (sessBtn) {
        state.selectedSessionKey = sessBtn.dataset.sessionKey;
        renderSessionsList();
        renderSessionDetail();
        return;
      }
      const presetBtn = e.target.closest("[data-preset-id]");
      if (presetBtn) {
        selectPreset(presetBtn.dataset.presetId);
        return;
      }
      const flowBtn = e.target.closest("[data-flow-id]");
      if (flowBtn) {
        state.selectedFlowId = flowBtn.dataset.flowId;
        renderFlowsList();
        renderFlowDetail();
        return;
      }
      const raceBtn = e.target.closest("[data-race-id]");
      if (raceBtn) {
        state.selectedRaceId = raceBtn.dataset.raceId;
        renderRacesList();
        renderArenaDetail();
        return;
      }
      const gateApprove = e.target.closest("[data-gate-approve]");
      if (gateApprove) {
        const [run_id, task_id] = gateApprove.dataset.gateApprove.split("|");
        dispatchMutation("gate", { kind: "resolve_gate", run_id, task_id, approved: true, feedback: null });
        showToast("Gate approved");
        return;
      }
      const gateReject = e.target.closest("[data-gate-reject]");
      if (gateReject) {
        const [run_id, task_id] = gateReject.dataset.gateReject.split("|");
        dispatchMutation("gate", {
          kind: "resolve_gate",
          run_id,
          task_id,
          approved: false,
          feedback: "Rejected in acc-deck",
        });
        showToast("Gate rejected");
        return;
      }
      const permBtn = e.target.closest("[data-perm-answer]");
      if (permBtn) {
        const [host_id, session_id, request_id, option_id] = permBtn.dataset.permAnswer.split("|");
        dispatchMutation("perm", {
          kind: "answer_permission",
          host_id,
          session_id,
          request_id,
          option_id,
        });
        showToast(`Sent permission answer: ${option_id}`);
        return;
      }
      const pickBtn = e.target.closest("[data-arena-pick]");
      if (pickBtn) {
        const [raceId, candidate_id, doMerge] = pickBtn.dataset.arenaPick.split("|");
        const squash = doMerge === "true";
        const res = await fetch(`/api/races/${encodeURIComponent(raceId)}/pick`, {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ candidate_id, merge: squash, squash }),
        });
        if (res.ok) {
          showToast(squash ? `Picked & merged ${candidate_id}` : `Picked ${candidate_id}`);
          await pollRaces();
        } else {
          showToast(await res.text());
        }
      }
    });
  }

  async function init() {
    bindEvents();
    const res = await fetch("/api/meta");
    state.meta = await res.json();

    $("ns-cwd").value = state.meta.default_cwd;
    $("fl-cwd").value = state.meta.default_cwd;
    $("ar-cwd").value = state.meta.default_cwd;
    $("ns-harness").innerHTML = state.meta.harnesses
      .map((h) => `<option value="${escapeHtml(h.slug)}">${escapeHtml(h.display_name)}</option>`)
      .join("");

    renderFlowPresets();
    selectPreset("demo-shell-swarm");
    renderCompetitorInputs();
    connectWs();
    pollRaces();
    setInterval(() => {
      if (state.activeTab === "arena" && state.races.some((r) => r.candidates?.some((c) => c.status === "running" || c.status === "queued"))) {
        pollRaces();
      }
    }, 2000);
  }

  init();
})();
