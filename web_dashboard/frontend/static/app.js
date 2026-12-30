// Web dashboard front-end logic. No build step: plain ES2020, fetch(), no framework.
// Every write action in this file follows the same two-step shape:
//   1. POST .../preview  -> server returns a token + exactly what will happen.
//   2. Show it to the user in a modal, require an explicit "确认提交" click.
//   3. POST .../confirm with that token -> server re-checks risk and executes.
// There is NO input anywhere in this file that lets a user type a position
// size or quantity directly into a request -- every number shown/sent was
// computed by the backend from the strategy's target vs. actual position.

const API = "/api/dashboard";
// Exchange whose positions/performance the dashboard shows ("mock" by default; set to
// "paper" in the 全自动交易 panel to watch the paper-trading account).
let EXCHANGE = localStorage.getItem("dashboardExchange") || "bybit";

// Bearer token for the dashboard API (DASHBOARD_API_TOKEN on the server). Kept in
// sessionStorage only; cleared and re-prompted on a 401.
function authHeaders() {
  let token = sessionStorage.getItem("dashboardApiToken");
  if (!token) {
    token = window.prompt("Dashboard API token (DASHBOARD_API_TOKEN):") || "";
    if (token) sessionStorage.setItem("dashboardApiToken", token);
  }
  return { Authorization: `Bearer ${token}` };
}

function checkAuth(res) {
  if (res.status === 401) sessionStorage.removeItem("dashboardApiToken");
}

async function getJSON(url) {
  const res = await fetch(url, { headers: authHeaders() });
  checkAuth(res);
  if (!res.ok) throw new Error(`${url} -> HTTP ${res.status}`);
  return res.json();
}

async function postJSON(url, body) {
  const res = await fetch(url, { method: "POST", headers: { "Content-Type": "application/json", ...authHeaders() }, body: JSON.stringify(body) });
  checkAuth(res);
  const data = await res.json().catch(() => ({}));
  if (!res.ok) throw new Error(data.detail || `${url} -> HTTP ${res.status}`);
  return data;
}

function fmtTime(ms) {
  if (!ms) return "-";
  return new Date(ms).toLocaleString();
}

// ---------------------------------------------------------------------
// Read-only panels
// ---------------------------------------------------------------------

async function loadPerformance() {
  let data;
  try {
    data = await getJSON(`${API}/performance?exchange=${encodeURIComponent(EXCHANGE)}`);
  } catch (e) {
    return;
  }
  const note = document.getElementById("performance-note");
  if (note) note.textContent = data.note;
  const readout = document.getElementById("holdings-readout");
  const canvas = document.getElementById("equity-canvas");
  if (!canvas) return;
  const dpr = window.devicePixelRatio || 1;
  const w = Math.max(canvas.clientWidth || 900, 320);
  const h = 170;
  canvas.width = Math.round(w * dpr);
  canvas.height = Math.round(h * dpr);
  const ctx = canvas.getContext("2d");
  ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
  ctx.clearRect(0, 0, w, h);
  ctx.fillStyle = "#000";
  ctx.fillRect(0, 0, w, h);

  const points = data.points || [];
  const last = points[points.length - 1];
  if (readout) {
    readout.innerHTML = points.length
      ? `<span>EXCH <b class="amber">${esc(data.exchange)}</b></span>` +
        `<span>SNAPSHOTS <b>${points.length}</b></span>` +
        `<span>持仓名义 <b class="amber">${fmtPrice(last.positions_value)}</b></span>` +
        `<span>未实现盈亏 <b class="${pctClass(last.unrealized_pnl)}">${Number(last.unrealized_pnl) >= 0 ? "+" : ""}${fmtPrice(last.unrealized_pnl)}</b></span>` +
        `<span>持仓数 <b>${esc(last.position_count)}</b></span>` +
        `<span>LAST <b>${fmtTime(last.snapshot_at_ms)}</b></span>`
      : `<span class="muted">EXCH <b>${esc(data.exchange)}</b> · 暂无持仓快照（对账服务启动后自动写入）</span>`;
  }
  if (!points.length) {
    ctx.fillStyle = "#8a8a8a";
    ctx.font = "11px monospace";
    ctx.textAlign = "left";
    ctx.fillText("NO POSITION SNAPSHOTS — 等待 reconciliation_service 写入 account_snapshots", 14, h / 2);
    return;
  }

  const padL = 72, padR = 72, padT = 14, padB = 24;
  const plotW = w - padL - padR;
  const plotH = h - padT - padB;
  const notional = points.map((p) => Number(p.positions_value) || 0);
  const pnls = points.map((p) => Number(p.unrealized_pnl) || 0);
  let nMin = Math.min(...notional), nMax = Math.max(...notional);
  if (nMax === nMin) { nMin -= Math.max(1, Math.abs(nMin) * 0.05); nMax += Math.max(1, Math.abs(nMax) * 0.05); }
  const nPad = (nMax - nMin) * 0.08;
  nMin -= nPad; nMax += nPad;
  let pMin = Math.min(0, ...pnls), pMax = Math.max(0, ...pnls);
  if (pMax === pMin) { pMin -= 1; pMax += 1; }
  const pPad = (pMax - pMin) * 0.12;
  pMin -= pPad; pMax += pPad;
  const xOf = (i) => padL + (i / Math.max(points.length - 1, 1)) * plotW;
  const yNotional = (v) => padT + (nMax - v) / (nMax - nMin) * plotH;
  const yPnl = (v) => padT + (pMax - v) / (pMax - pMin) * plotH;

  ctx.font = "10px monospace";
  for (let i = 0; i <= 4; i++) {
    const y = padT + (i / 4) * plotH;
    ctx.strokeStyle = "#241800";
    ctx.lineWidth = 1;
    ctx.beginPath(); ctx.moveTo(padL, y); ctx.lineTo(w - padR, y); ctx.stroke();
    ctx.fillStyle = "#c47700";
    ctx.textAlign = "right";
    ctx.fillText(fmtPrice(nMax - (i / 4) * (nMax - nMin)), padL - 6, y + 3);
    ctx.fillStyle = "#33ccff";
    ctx.textAlign = "left";
    ctx.fillText(fmtPrice(pMax - (i / 4) * (pMax - pMin)), w - padR + 6, y + 3);
  }
  // 未实现盈亏零轴
  const yZero = yPnl(0);
  if (yZero >= padT && yZero <= padT + plotH) {
    ctx.save();
    ctx.setLineDash([3, 3]);
    ctx.strokeStyle = "#1b4a5a";
    ctx.beginPath(); ctx.moveTo(padL, yZero); ctx.lineTo(w - padR, yZero); ctx.stroke();
    ctx.restore();
  }
  // 时间轴
  ctx.fillStyle = "#8a8a8a";
  ctx.textAlign = "left";
  ctx.fillText(fmtTime(points[0].snapshot_at_ms), padL, h - 6);
  ctx.textAlign = "right";
  ctx.fillText(fmtTime(last.snapshot_at_ms), w - padR, h - 6);

  // 持仓名义市值曲线（深琥珀 + 面积）
  ctx.beginPath();
  points.forEach((p, i) => i === 0 ? ctx.moveTo(xOf(i), yNotional(notional[i])) : ctx.lineTo(xOf(i), yNotional(notional[i])));
  ctx.strokeStyle = "#c47700";
  ctx.lineWidth = 1.8;
  ctx.stroke();
  ctx.lineTo(xOf(points.length - 1), padT + plotH);
  ctx.lineTo(xOf(0), padT + plotH);
  ctx.closePath();
  ctx.fillStyle = "rgba(196,119,0,0.10)";
  ctx.fill();
  // 未实现盈亏曲线（青色）
  ctx.beginPath();
  points.forEach((p, i) => i === 0 ? ctx.moveTo(xOf(i), yPnl(pnls[i])) : ctx.lineTo(xOf(i), yPnl(pnls[i])));
  ctx.strokeStyle = "#33ccff";
  ctx.lineWidth = 1.4;
  ctx.stroke();
  // 最新点
  ctx.fillStyle = "#c47700";
  ctx.fillRect(xOf(points.length - 1) - 2, yNotional(notional[notional.length - 1]) - 2, 4, 4);
}

async function loadRiskStatus() {
  const data = await getJSON(`${API}/risk_status`);
  const el = document.getElementById("risk-status");
  const halted = data.trading_halted;
  el.innerHTML = `
    <span class="pill ${halted ? "bad" : "ok"}">${halted ? "交易已暂停 (kill switch)" : "正常交易中"}</span>
    <span>日内已实现盈亏: <b>${data.realized_pnl_today}</b></span>
    <span>日内未实现盈亏: <b>${data.unrealized_pnl_today}</b></span>
    <span>日内亏损限额: ${data.daily_loss_limit}</span>
    <span>今日拒单次数: ${data.rejection_count_today}</span>
    ${data.last_rejection_reason ? `<span class="pill warn">最近一次拒绝: ${data.last_rejection_reason}</span>` : ""}
  `;
}

async function loadPositionsAndTargets() {
  const data = await getJSON(`${API}/positions?exchange=${encodeURIComponent(EXCHANGE)}`);
  const posBody = document.querySelector("#positions-table tbody");
  posBody.innerHTML = data.positions.length
    ? data.positions.map((p) => `<tr><td>${p.symbol_canonical}</td><td>${p.side}</td><td>${p.quantity}</td><td>${p.unrealized_pnl}</td></tr>`).join("")
    : `<tr><td colspan="4" class="muted">暂无持仓数据（account_snapshots 为空）</td></tr>`;

  const targetBody = document.querySelector("#target-table tbody");
  targetBody.innerHTML = data.target_vs_actual.length
    ? data.target_vs_actual
        .map((r) => {
          const delta = parseFloat(r.delta_quantity);
          const deltaClass = delta > 0 ? "diff-pos" : delta < 0 ? "diff-neg" : "";
          return `<tr>
            <td>${r.symbol_canonical}</td>
            <td>${r.current_quantity}</td>
            <td>${r.target_quantity}</td>
            <td class="${deltaClass}">${r.delta_quantity}</td>
            <td class="muted">${r.reference_price_source}</td>
            <td><span class="pill ${r.within_threshold ? "ok" : "warn"}">${r.within_threshold ? "接近目标" : "偏离目标"}</span></td>
          </tr>`;
        })
        .join("")
    : `<tr><td colspan="6" class="muted">策略未配置任何目标权重</td></tr>`;
}

async function loadOrders() {
  const data = await getJSON(`${API}/orders?limit=20`);
  const body = document.querySelector("#orders-table tbody");
  body.innerHTML = data.orders.length
    ? data.orders.map((o) => `<tr><td>${o.symbol_canonical}</td><td>${o.side}</td><td>${o.status}</td><td>${o.quantity}</td><td>${fmtTime(o.updated_at_ms)}</td></tr>`).join("")
    : `<tr><td colspan="5" class="muted">暂无订单记录</td></tr>`;
}

async function loadAuditLog() {
  const data = await getJSON(`${API}/audit_log?limit=30`);
  const body = document.querySelector("#audit-table tbody");
  body.innerHTML = data.entries.length
    ? data.entries
        .map(
          (e) => `<tr>
        <td>${fmtTime(e.timestamp_ms)}</td>
        <td>${e.action_type}</td>
        <td>${e.step}</td>
        <td>${e.actor}</td>
        <td>${e.risk_result_json ? (e.risk_result_json.passed ? '<span class="pill ok">通过</span>' : `<span class="pill bad">${e.risk_result_json.reason || "拒绝"}</span>`) : "-"}</td>
      </tr>`
        )
        .join("")
    : `<tr><td colspan="5" class="muted">暂无审计日志</td></tr>`;
}

let currentParamsSchema = [];

async function loadParams() {
  const data = await getJSON(`${API}/strategy_params`);
  currentParamsSchema = data.params;
  const body = document.querySelector("#params-table tbody");
  body.innerHTML = data.params
    .map(
      (p) => `<tr>
      <td><code>${p.name}</code></td>
      <td>${p.current_value}</td>
      <td class="muted">${p.default_value}</td>
      <td class="muted">${p.min_value ?? "-"} ~ ${p.max_value ?? "-"}</td>
      <td class="muted">${p.description}</td>
      <td><input data-param="${p.name}" value="${p.current_value}" /></td>
    </tr>`
    )
    .join("");
}

async function loadAllocations() {
  const data = await getJSON(`${API}/allocations`);
  const note = document.getElementById("allocation-cap-note");
  note.textContent = data.account_notional_cap !== null
    ? `账户可用资金上限（来源: ${data.account_notional_cap_source}）: ${data.account_notional_cap} · 已分配（仅启用实例）: ${data.total_allocated}`
    : `账户可用资金上限当前不可用（来源: ${data.account_notional_cap_source}） —— account_snapshots 没有快照，新增/调整分配会被拒绝，见 README「已知限制」`;
  const body = document.querySelector("#allocation-table tbody");
  body.innerHTML = data.instances.length
    ? data.instances
        .map(
          (i) => `<tr>
            <td><code>${i.instance_id}</code></td>
            <td>${i.strategy_name}</td>
            <td>${i.exchange}</td>
            <td class="muted">${i.symbols.join(", ")}</td>
            <td>${i.notional_allocation}</td>
            <td>${i.pct_of_account_cap !== null ? i.pct_of_account_cap + "%" : "-"}</td>
            <td><span class="pill ${i.enabled ? "ok" : "warn"}">${i.enabled ? "启用" : "停用"}</span></td>
          </tr>`
        )
        .join("")
    : `<tr><td colspan="7" class="muted">尚未注册任何策略实例</td></tr>`;
}

async function refreshAll() {
  await Promise.all([loadAutoTrader(), loadPerformance(), loadRiskStatus(), loadPositionsAndTargets(), loadOrders(), loadParams(), loadAuditLog(), loadAllocations()]);
}

// ---------------------------------------------------------------------
// 全自动交易 (execution/auto_trader.py): mode / status / plan approval / flatten
// ---------------------------------------------------------------------

let autoPendingPlanId = null;
let pendingAutoAction = null;

function esc(v) {
  return String(v ?? "-").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));
}

async function loadAutoTrader() {
  const el = document.getElementById("auto-status");
  if (!el) return;
  let data;
  try {
    data = await getJSON(`${API}/auto_trader/status`);
  } catch (e) {
    el.textContent = "无法读取自动交易状态: " + e.message;
    return;
  }
  const mode = data.control.mode;
  const runner = data.runner || {};
  const last = runner.last_cycle || {};
  const acct = data.account || {};
  const modeCls = mode === "AUTO" ? "ok" : mode === "PAUSED" ? "bad" : "warn";
  el.innerHTML = [
    `<span class="pill ${modeCls}">模式 ${esc(mode)}</span>`,
    data.trading_halted ? `<span class="pill bad">Kill Switch 已启用</span>` : `<span class="pill ok">Kill Switch 未启用</span>`,
    `<span class="pill ${runner.running ? "ok" : "bad"}">Runner ${runner.running ? "运行中" : "未运行"} · 心跳 ${esc(fmtTime(runner.heartbeat_ms))}</span>`,
    `<span>${esc(data.exchange)}/${esc(data.market)}</span>`,
    `<span>上个周期 ${esc(last.cycle_id)} → <b>${esc(last.status)}</b>（连续错误 ${esc(runner.consecutive_errors ?? 0)}）</span>`,
    `<span>下个周期 ${esc(fmtTime(runner.next_cycle_at_ms))}</span>`,
  ].join(" ");
  if (data.control.reason) el.innerHTML += ` <span class="muted">原因：${esc(data.control.reason)}（${esc(data.control.updated_by)}）</span>`;
  document.getElementById("auto-account").innerHTML = acct.equity !== undefined
    ? `权益 <b>${esc(acct.equity)}</b> ${esc(acct.quote_asset)} · 初始 ${esc(acct.initial_equity)} · 总盈亏 <b>${esc(acct.total_pnl)}</b> · 已实现 ${esc(acct.realized_pnl)} · 未实现 ${esc(acct.unrealized_pnl)} · 手续费 ${esc(acct.fees_paid)} · 更新 ${esc(fmtTime(acct.updated_at_ms))}`
    : "暂无模拟盘账户数据（auto_trader 运行一个周期后出现）";
  const plan = data.pending_plan;
  const planEl = document.getElementById("auto-plan");
  autoPendingPlanId = plan && plan.status === "PENDING" ? plan.plan_id : null;
  document.getElementById("btn-auto-approve").disabled = !autoPendingPlanId;
  document.getElementById("btn-auto-reject").disabled = !autoPendingPlanId;
  planEl.innerHTML = plan
    ? `<div class="muted">计划 ${esc(plan.plan_id)} 状态 <b>${esc(plan.status)}</b> · 过期 ${esc(fmtTime(plan.expires_at_ms))}${plan.decided_by ? " · 处理人 " + esc(plan.decided_by) : ""}</div>` +
      `<table><thead><tr><th>交易对</th><th>方向</th><th>数量</th><th>参考价</th><th>预估金额</th></tr></thead><tbody>` +
      plan.orders.map((o) => `<tr><td>${esc(o.symbol_canonical)}</td><td>${esc(o.side)}</td><td>${esc(o.quantity)}</td><td>${esc(o.reference_price)}</td><td>${esc(o.estimated_notional)}</td></tr>`).join("") +
      `</tbody></table>`
    : `<span class="muted">无待审批计划</span>`;
  const fl = data.flatten;
  document.getElementById("auto-flatten-status").textContent = fl ? `最近一键平仓：${fl.status}（${fl.requested_by}，${fmtTime(fl.requested_at_ms)}）` : "";
  document.querySelector("#auto-cycles tbody").innerHTML = (data.recent_cycles || [])
    .map((c) => {
      const s = c.summary || {};
      return `<tr><td>${esc(fmtTime(c.started_at_ms))}</td><td>${esc(c.cycle_id)}</td><td>${esc(c.mode)}</td><td>${esc(c.status)}</td><td>${(s.orders || []).length}</td><td>${esc((s.errors || []).join("; ") || "")}</td></tr>`;
    })
    .join("") || `<tr><td colspan="6" class="muted">暂无周期记录</td></tr>`;
}

async function setAutoMode(mode) {
  const msg = document.getElementById("auto-msg");
  const reason = window.prompt(`切换模式为 ${mode}，原因（可选）：`, "") ?? null;
  try {
    await postJSON(`${API}/auto_trader/mode`, { mode, reason });
    msg.textContent = `模式已切换为 ${mode}`;
  } catch (e) {
    msg.textContent = "切换失败: " + e.message;
  }
  refreshAll();
}

document.getElementById("btn-auto-mode-auto").addEventListener("click", () => setAutoMode("AUTO"));
document.getElementById("btn-auto-mode-approval").addEventListener("click", () => setAutoMode("APPROVAL"));
document.getElementById("btn-auto-mode-paused").addEventListener("click", () => setAutoMode("PAUSED"));

document.getElementById("auto-exchange").value = EXCHANGE;
document.getElementById("btn-auto-exchange").addEventListener("click", () => {
  EXCHANGE = document.getElementById("auto-exchange").value.trim() || "mock";
  localStorage.setItem("dashboardExchange", EXCHANGE);
  refreshAll();
});

function openAutoModal(title, bodyHtml, action) {
  pendingAutoAction = action;
  document.getElementById("auto-modal-title").textContent = title;
  document.getElementById("auto-modal-body").innerHTML = bodyHtml;
  document.getElementById("auto-modal").classList.add("open");
}

document.getElementById("btn-auto-approve").addEventListener("click", async () => {
  const msg = document.getElementById("auto-msg");
  try {
    const preview = await postJSON(`${API}/auto_trader/plan/preview`, { plan_id: autoPendingPlanId });
    const rows = preview.plan.orders.map((o) => `<tr><td>${esc(o.symbol_canonical)}</td><td>${esc(o.side)}</td><td>${esc(o.quantity)}</td><td>${esc(o.estimated_notional)}</td></tr>`).join("");
    openAutoModal("二次确认：批准自动交易计划", `<table><thead><tr><th>交易对</th><th>方向</th><th>数量</th><th>预估金额</th></tr></thead><tbody>${rows}</tbody></table><p class="muted">批准后由 auto_trader 在数秒内执行（执行前仍会检查 kill switch 与风控）。</p>`,
      () => postJSON(`${API}/auto_trader/plan/approve`, { plan_id: preview.plan.plan_id, token: preview.token }));
  } catch (e) {
    msg.textContent = "预览失败: " + e.message;
  }
});

document.getElementById("btn-auto-reject").addEventListener("click", async () => {
  const msg = document.getElementById("auto-msg");
  const reason = window.prompt("拒绝原因（可选）：", "") ?? null;
  try {
    await postJSON(`${API}/auto_trader/plan/reject`, { plan_id: autoPendingPlanId, reason });
    msg.textContent = "计划已拒绝";
  } catch (e) {
    msg.textContent = "拒绝失败: " + e.message;
  }
  refreshAll();
});

document.getElementById("btn-auto-flatten").addEventListener("click", async () => {
  const msg = document.getElementById("auto-msg");
  try {
    const preview = await postJSON(`${API}/auto_trader/flatten/preview`, {});
    const rows = (preview.positions || []).map((p) => `<tr><td>${esc(p.symbol_canonical)}</td><td>${esc(p.side)}</td><td>${esc(p.quantity)}</td></tr>`).join("") || `<tr><td colspan="3" class="muted">（最近一次账户摘要中无持仓）</td></tr>`;
    openAutoModal("二次确认：一键平仓（Flatten all）", `<p>${esc(preview.note)}</p><table><thead><tr><th>交易对</th><th>方向</th><th>数量</th></tr></thead><tbody>${rows}</tbody></table>`,
      () => postJSON(`${API}/auto_trader/flatten/confirm`, { request_id: preview.request_id, token: preview.token }));
  } catch (e) {
    msg.textContent = "预览失败: " + e.message;
  }
});

document.getElementById("auto-cancel-btn").addEventListener("click", () => {
  document.getElementById("auto-modal").classList.remove("open");
  pendingAutoAction = null;
});

document.getElementById("auto-confirm-btn").addEventListener("click", async () => {
  if (!pendingAutoAction) return;
  const msg = document.getElementById("auto-msg");
  try {
    await pendingAutoAction();
    msg.textContent = "已提交，auto_trader 将在下一次轮询时执行。";
  } catch (e) {
    msg.textContent = "提交失败: " + e.message;
  } finally {
    document.getElementById("auto-modal").classList.remove("open");
    pendingAutoAction = null;
    refreshAll();
  }
});

// ---------------------------------------------------------------------
// Rebalance: preview -> modal -> confirm
// ---------------------------------------------------------------------

let pendingRebalance = null;

document.getElementById("btn-preview-rebalance").addEventListener("click", async () => {
  const msg = document.getElementById("rebalance-msg");
  msg.textContent = "正在计算目标仓位差异与风控预检…";
  try {
    const preview = await postJSON(`${API}/rebalance/preview?exchange=${encodeURIComponent(EXCHANGE)}`, { actor: "web-dashboard-user" });
    pendingRebalance = preview;
    msg.textContent = "";
    const body = document.getElementById("rebalance-modal-orders");
    body.innerHTML = preview.planned_orders.length
      ? preview.planned_orders.map((o) => `<tr><td>${o.exchange}</td><td>${o.symbol_canonical}</td><td>${o.side}</td><td>${o.quantity}</td><td>${o.reference_price}</td><td>${o.estimated_notional}</td></tr>`).join("")
      : `<tr><td colspan="6" class="muted">当前持仓已与目标一致，无需调仓</td></tr>`;
    const riskEl = document.getElementById("rebalance-modal-risk");
    riskEl.innerHTML = preview.risk_result.passed
      ? `<span class="pill ok">风控预检通过</span>（confirm 时会重新检查一次实时状态）`
      : `<span class="pill bad">风控预检未通过: ${preview.risk_result.reason}</span>（即使点击确认，confirm 阶段仍会再次拒绝）`;
    document.getElementById("rebalance-modal").classList.add("open");
  } catch (e) {
    msg.textContent = "预览失败: " + e.message;
  }
});

document.getElementById("rebalance-cancel-btn").addEventListener("click", () => {
  document.getElementById("rebalance-modal").classList.remove("open");
  pendingRebalance = null;
});

document.getElementById("rebalance-confirm-btn").addEventListener("click", async () => {
  if (!pendingRebalance) return;
  const actor = document.getElementById("rebalance-actor").value.trim() || "web-dashboard-user";
  const msg = document.getElementById("rebalance-msg");
  try {
    const result = await postJSON(`${API}/rebalance/confirm?exchange=${encodeURIComponent(EXCHANGE)}`, {
      request_id: pendingRebalance.request_id,
      token: pendingRebalance.token,
      actor,
    });
    msg.textContent = result.accepted ? "调仓已提交。" : "调仓被拒绝: " + (result.error || "未知原因");
  } catch (e) {
    msg.textContent = "提交失败: " + e.message;
  } finally {
    document.getElementById("rebalance-modal").classList.remove("open");
    pendingRebalance = null;
    refreshAll();
  }
});

// ---------------------------------------------------------------------
// Strategy params: preview -> modal -> confirm
// ---------------------------------------------------------------------

let pendingParams = null;

document.getElementById("btn-preview-params").addEventListener("click", async () => {
  const msg = document.getElementById("params-msg");
  const newValues = {};
  document.querySelectorAll("#params-table input[data-param]").forEach((input) => {
    newValues[input.dataset.param] = input.value;
  });
  try {
    const preview = await postJSON(`${API}/params/preview`, { actor: "web-dashboard-user", new_values: newValues });
    pendingParams = { ...preview, new_values: newValues };
    msg.textContent = "";
    const body = document.getElementById("params-modal-changes");
    body.innerHTML = preview.changes.map((c) => `<tr><td><code>${c.name}</code></td><td>${c.old_value}</td><td><b>${c.new_value}</b></td></tr>`).join("");
    const riskEl = document.getElementById("params-modal-risk");
    riskEl.innerHTML = preview.risk_result.passed ? `<span class="pill ok">风控预检通过</span>` : `<span class="pill bad">风控预检未通过: ${preview.risk_result.reason}</span>`;
    document.getElementById("params-modal").classList.add("open");
  } catch (e) {
    msg.textContent = "预览失败: " + e.message;
  }
});

document.getElementById("params-cancel-btn").addEventListener("click", () => {
  document.getElementById("params-modal").classList.remove("open");
  pendingParams = null;
});

document.getElementById("params-confirm-btn").addEventListener("click", async () => {
  if (!pendingParams) return;
  const actor = document.getElementById("params-actor").value.trim() || "web-dashboard-user";
  const msg = document.getElementById("params-msg");
  try {
    const result = await postJSON(`${API}/params/confirm`, {
      request_id: pendingParams.request_id,
      token: pendingParams.token,
      actor,
      new_values: pendingParams.new_values,
    });
    msg.textContent = result.accepted ? "参数已更新。" : "参数修改被拒绝: " + (result.error || "未知原因");
  } catch (e) {
    msg.textContent = "提交失败: " + e.message;
  } finally {
    document.getElementById("params-modal").classList.remove("open");
    pendingParams = null;
    refreshAll();
  }
});

// ---------------------------------------------------------------------
// Strategy-instance capital allocation: preview -> modal -> confirm
// ---------------------------------------------------------------------

let pendingAllocation = null;

document.getElementById("btn-preview-allocation").addEventListener("click", async () => {
  const msg = document.getElementById("allocation-msg");
  const instanceId = document.getElementById("alloc-instance-id").value.trim();
  const notional = document.getElementById("alloc-notional").value.trim();
  const strategyName = document.getElementById("alloc-strategy-name").value.trim();
  const exchange = document.getElementById("alloc-exchange").value.trim();
  const symbolsRaw = document.getElementById("alloc-symbols").value.trim();
  const enabled = document.getElementById("alloc-enabled").checked;

  if (!instanceId || !notional) {
    msg.textContent = "请至少填写 实例ID 和 分配额度";
    return;
  }
  const body = {
    actor: "web-dashboard-user",
    instance_id: instanceId,
    notional_allocation: notional,
    strategy_name: strategyName || null,
    exchange: exchange || null,
    symbols: symbolsRaw ? symbolsRaw.split(",").map((s) => s.trim()).filter(Boolean) : null,
    enabled,
  };
  msg.textContent = "正在校验分配总和与账户可用资金…";
  try {
    const preview = await postJSON(`${API}/allocations/preview`, body);
    pendingAllocation = { ...preview, _confirmBody: body };
    msg.textContent = "";
    const fieldsBody = document.getElementById("allocation-modal-fields");
    const p = preview.instance_preview;
    fieldsBody.innerHTML = [
      ["实例ID", p.instance_id], ["是否新增", p.is_new ? "是" : "否（调整已有实例）"],
      ["策略", p.strategy_name], ["交易所", p.exchange], ["交易对", p.symbols.join(", ")],
      ["分配额度", p.notional_allocation], ["启用", p.enabled ? "是" : "否"],
      ["其他实例合计", preview.other_instances_total_allocated],
      ["确认后总分配", preview.total_allocated_after],
      ["账户可用资金上限", preview.account_notional_cap ?? `不可用（${preview.account_notional_cap_source}）`],
    ].map(([k, v]) => `<tr><td>${k}</td><td>${v}</td></tr>`).join("");
    const riskEl = document.getElementById("allocation-modal-risk");
    riskEl.innerHTML = preview.risk_result.passed
      ? `<span class="pill ok">校验通过</span>（confirm 时会重新校验一次实时状态）`
      : `<span class="pill bad">校验未通过: ${preview.risk_result.reason}</span>（即使点击确认，confirm 阶段仍会再次拒绝）`;
    document.getElementById("allocation-modal").classList.add("open");
  } catch (e) {
    msg.textContent = "预览失败: " + e.message;
  }
});

document.getElementById("allocation-cancel-btn").addEventListener("click", () => {
  document.getElementById("allocation-modal").classList.remove("open");
  pendingAllocation = null;
});

document.getElementById("allocation-confirm-btn").addEventListener("click", async () => {
  if (!pendingAllocation) return;
  const actor = document.getElementById("allocation-actor").value.trim() || "web-dashboard-user";
  const msg = document.getElementById("allocation-msg");
  try {
    const result = await postJSON(`${API}/allocations/confirm`, {
      request_id: pendingAllocation.request_id,
      token: pendingAllocation.token,
      actor,
      ...pendingAllocation._confirmBody,
    });
    msg.textContent = result.accepted ? "分配已生效。" : "分配被拒绝: " + (result.error || "未知原因");
  } catch (e) {
    msg.textContent = "提交失败: " + e.message;
  } finally {
    document.getElementById("allocation-modal").classList.remove("open");
    pendingAllocation = null;
    refreshAll();
  }
});

// ---------------------------------------------------------------------
// Bloomberg-style terminal chrome: clock, ticker tape, function keys
// ---------------------------------------------------------------------

function tickClock() {
  const now = new Date();
  const fmt = (d) => d.toTimeString().slice(0, 8);
  const local = document.getElementById("clock-local");
  const utc = document.getElementById("clock-utc");
  if (local) local.textContent = fmt(now);
  if (utc) utc.textContent = now.toISOString().slice(11, 19);
}

function fmtPrice(v) {
  if (v === null || v === undefined || !isFinite(Number(v))) return "-";
  const n = Number(v);
  if (n >= 1000) return n.toLocaleString("en-US", { maximumFractionDigits: 2 });
  if (n >= 1) return n.toLocaleString("en-US", { maximumFractionDigits: 4 });
  return n.toLocaleString("en-US", { maximumFractionDigits: 6 });
}

function fmtMcap(v) {
  if (v === null || v === undefined || !isFinite(Number(v))) return "-";
  return (Number(v) / 1e9).toFixed(1);
}

function fmtPct(v) {
  if (v === null || v === undefined || !isFinite(Number(v))) return "-";
  const n = Number(v);
  return (n >= 0 ? "+" : "") + n.toFixed(2) + "%";
}

function pctClass(v) {
  if (v === null || v === undefined || !isFinite(Number(v))) return "";
  return Number(v) >= 0 ? "up" : "down";
}

async function loadMarketTop10() {
  try {
    const data = await getJSON(`${API}/market/top10`);
    const rows = data.constituents || [];
    const one = rows
      .map((c) => `<span class="tape-item"><span class="sym">${esc(c.symbol)}</span> <span class="px">${fmtPrice(c.price_usd)}</span> <span class="${pctClass(c.change_24h_pct)}">${fmtPct(c.change_24h_pct)}</span></span>`)
      .join("");
    const tape = document.getElementById("tape-track");
    if (tape && one) tape.innerHTML = one + one;

    const body = document.querySelector("#market-top10-table tbody");
    if (body) {
      body.innerHTML = rows.length
        ? rows.map((c) => `<tr>
            <td class="muted">${esc(c.rank ?? "-")}</td>
            <td class="amber"><b>${esc(c.symbol)}</b></td>
            <td class="num">${fmtPrice(c.price_usd)}</td>
            <td class="num">${fmtMcap(c.market_cap_usd)}</td>
            <td class="num ${pctClass(c.change_24h_pct)}">${fmtPct(c.change_24h_pct)}</td>
            <td class="num muted">10.0</td>
          </tr>`).join("")
        : `<tr><td colspan="6" class="muted">暂无成分数据</td></tr>`;
    }
    if (data.stale) {
      const st = document.getElementById("ew-status");
      if (st && st.dataset.marketStale !== "1") st.textContent = "CACHED";
    }
  } catch (e) {
    // Market reference data is optional; do not break the rest of the dashboard.
  }
}

// ---------------------------------------------------------------------
// Top10 equal-weighted price index candlestick chart (canvas, no CDN)
// ---------------------------------------------------------------------

let EW_INTERVAL = "1h";
let EW_CANDLES = [];
let EW_GEOM = null;

function fmtBarTime(ms, interval) {
  const d = new Date(ms);
  const p = (n) => String(n).padStart(2, "0");
  const date = `${p(d.getMonth() + 1)}-${p(d.getDate())}`;
  if (interval === "1d" || interval === "1w" || interval === "1M") return `${d.getFullYear()}-${date}`;
  return `${date} ${p(d.getHours())}:${p(d.getMinutes())}`;
}

function drawEWChart(candles, interval) {
  const canvas = document.getElementById("ew-kline-canvas");
  if (!canvas) return;
  const dpr = window.devicePixelRatio || 1;
  const w = Math.max(canvas.clientWidth || 900, 320);
  const h = 340;
  canvas.width = Math.round(w * dpr);
  canvas.height = Math.round(h * dpr);
  const ctx = canvas.getContext("2d");
  ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
  ctx.clearRect(0, 0, w, h);
  ctx.fillStyle = "#000";
  ctx.fillRect(0, 0, w, h);

  if (!candles || !candles.length) {
    ctx.fillStyle = "#8a8a8a";
    ctx.font = "12px monospace";
    ctx.fillText("NO MARKET DATA — 行情源暂不可用，稍后自动重试", 18, h / 2);
    EW_GEOM = null;
    return;
  }

  const padL = 58, padR = 66, padT = 14, padB = 26;
  const plotW = w - padL - padR;
  const plotH = h - padT - padB;
  let rawMin = Infinity, rawMax = -Infinity;
  for (const c of candles) {
    rawMin = Math.min(rawMin, c.l);
    rawMax = Math.max(rawMax, c.h);
  }
  rawMin = Math.min(rawMin, 100);
  rawMax = Math.max(rawMax, 100);
  const span = (rawMax - rawMin) || 1;
  const minY = rawMin - span * 0.06;
  const maxY = rawMax + span * 0.06;
  const yOf = (v) => padT + (maxY - v) / (maxY - minY) * plotH;
  const stepX = plotW / candles.length;
  const xOf = (i) => padL + (i + 0.5) * stepX;
  const barW = Math.max(1.5, Math.min(11, stepX * 0.68));

  ctx.font = "10px monospace";
  // Horizontal grid + price axis
  for (let i = 0; i <= 5; i++) {
    const val = minY + (i / 5) * (maxY - minY);
    const y = yOf(val);
    ctx.strokeStyle = "#241800";
    ctx.lineWidth = 1;
    ctx.beginPath(); ctx.moveTo(padL, y); ctx.lineTo(w - padR, y); ctx.stroke();
    ctx.fillStyle = "#8a8a8a";
    ctx.textAlign = "right";
    ctx.fillText(val.toFixed(2), padL - 6, y + 3);
  }
  // Vertical grid + time axis
  const labelEvery = Math.max(1, Math.round(candles.length / Math.max(4, Math.floor(plotW / 110))));
  ctx.textAlign = "center";
  for (let i = 0; i < candles.length; i += labelEvery) {
    const x = xOf(i);
    ctx.strokeStyle = "#1c1400";
    ctx.beginPath(); ctx.moveTo(x, padT); ctx.lineTo(x, padT + plotH); ctx.stroke();
    ctx.fillStyle = "#8a8a8a";
    ctx.fillText(fmtBarTime(candles[i].t, interval), x, h - 8);
  }
  // Base 100 reference
  const y100 = yOf(100);
  ctx.save();
  ctx.setLineDash([4, 4]);
  ctx.strokeStyle = "#33ccff";
  ctx.beginPath(); ctx.moveTo(padL, y100); ctx.lineTo(w - padR, y100); ctx.stroke();
  ctx.restore();
  ctx.fillStyle = "#33ccff";
  ctx.textAlign = "left";
  ctx.fillText("BASE 100", padL + 4, y100 - 4);

  // Candles: 中国习惯 涨红跌绿
  for (let i = 0; i < candles.length; i++) {
    const c = candles[i];
    const x = xOf(i);
    const isUp = c.c >= c.o;
    const color = isUp ? "#ff4d4d" : "#22cc66";
    ctx.strokeStyle = color;
    ctx.fillStyle = color;
    ctx.lineWidth = 1;
    ctx.beginPath();
    ctx.moveTo(x, yOf(c.h)); ctx.lineTo(x, yOf(c.l));
    ctx.stroke();
    const yo = yOf(c.o), yc = yOf(c.c);
    const top = Math.min(yo, yc);
    const bh = Math.max(1, Math.abs(yc - yo));
    ctx.fillRect(x - barW / 2, top, barW, bh);
  }

  // Last price line + tag
  const last = candles[candles.length - 1];
  const yLast = yOf(last.c);
  ctx.save();
  ctx.setLineDash([3, 3]);
  ctx.strokeStyle = "#c47700";
  ctx.beginPath(); ctx.moveTo(padL, yLast); ctx.lineTo(w - padR, yLast); ctx.stroke();
  ctx.restore();
  ctx.fillStyle = "#c47700";
  ctx.fillRect(w - padR + 2, yLast - 8, padR - 4, 16);
  ctx.fillStyle = "#000";
  ctx.textAlign = "center";
  ctx.font = "bold 10px monospace";
  ctx.fillText(last.c.toFixed(2), w - padR / 2, yLast + 3);

  EW_GEOM = { candles, interval, padL, padR, padT, padB, plotW, plotH, minY, maxY, yOf, xOf, stepX, w, h };
}

function setEWReadout(c) {
  const el = document.getElementById("ew-readout");
  if (!el || !c) return;
  const up = c.c >= c.o;
  el.innerHTML = [
    `<span>O <b>${c.o.toFixed(2)}</b></span>`,
    `<span>H <b>${c.h.toFixed(2)}</b></span>`,
    `<span>L <b>${c.l.toFixed(2)}</b></span>`,
    `<span>C <b class="${up ? "up" : "down"}">${c.c.toFixed(2)}</b></span>`,
  ].join("");
}

async function loadEqualWeightKline() {
  const status = document.getElementById("ew-status");
  if (status) { status.textContent = "LOADING"; status.className = "pill info"; }
  try {
    const data = await getJSON(`${API}/market/equal_weight_kline?interval=${encodeURIComponent(EW_INTERVAL)}`);
    EW_CANDLES = data.candles || [];
    drawEWChart(EW_CANDLES, EW_INTERVAL);
    setEWReadout(EW_CANDLES[EW_CANDLES.length - 1]);
    const chg = Number(data.change_pct || 0);
    if (status) {
      const tag = data.source === "offline_demo" ? "OFFLINE DEMO" : data.stale ? "CACHED" : "LIVE";
      status.textContent = tag + " · " + (chg >= 0 ? "+" : "") + chg.toFixed(2) + "%";
      status.className = "pill " + (data.source === "offline_demo" ? "warn" : chg >= 0 ? "bad" : "ok");
    }
    const note = document.getElementById("ew-note");
    if (note) note.textContent = `${data.note} · 成分 ${data.constituent_count} · 权重各 ${(100 / (data.constituent_count || 10)).toFixed(0)}% · 数据源 ${data.source}`;
    const upd = document.getElementById("ew-updated");
    if (upd) upd.textContent = "UPDATE " + fmtTime(data.updated_at_ms) + (data.top10_stale ? " [MCAP CACHED]" : "");
  } catch (e) {
    EW_CANDLES = [];
    drawEWChart([], EW_INTERVAL);
    if (status) { status.textContent = "UNAVAILABLE"; status.className = "pill warn"; }
    const note = document.getElementById("ew-note");
    if (note) note.textContent = "行情源暂不可用：" + e.message + "（不影响交易与风控面板）";
  }
}

function setupChartInteractions() {
  document.querySelectorAll("#tf-group button").forEach((btn) => {
    btn.addEventListener("click", () => {
      EW_INTERVAL = btn.dataset.tf;
      document.querySelectorAll("#tf-group button").forEach((b) => b.classList.toggle("on", b === btn));
      loadEqualWeightKline();
    });
  });

  const canvas = document.getElementById("ew-kline-canvas");
  const tip = document.getElementById("ew-tooltip");
  if (!canvas || !tip) return;

  canvas.addEventListener("mousemove", (ev) => {
    if (!EW_GEOM) return;
    const g = EW_GEOM;
    const rect = canvas.getBoundingClientRect();
    const mx = ev.clientX - rect.left;
    const my = ev.clientY - rect.top;
    if (mx < g.padL || mx > g.w - g.padR || my < g.padT || my > g.padT + g.plotH) {
      tip.style.display = "none";
      return;
    }
    const idx = Math.max(0, Math.min(g.candles.length - 1, Math.floor((mx - g.padL) / g.stepX)));
    const c = g.candles[idx];
    setEWReadout(c);
    drawEWChart(g.candles, g.interval);
    // Crosshair
    const ctx = canvas.getContext("2d");
    const dpr = window.devicePixelRatio || 1;
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    ctx.save();
    ctx.setLineDash([2, 2]);
    ctx.strokeStyle = "#c47700";
    ctx.beginPath();
    ctx.moveTo(g.xOf(idx), g.padT); ctx.lineTo(g.xOf(idx), g.padT + g.plotH);
    ctx.moveTo(g.padL, my); ctx.lineTo(g.w - g.padR, my);
    ctx.stroke();
    ctx.restore();
    const val = g.maxY - (my - g.padT) / g.plotH * (g.maxY - g.minY);
    ctx.fillStyle = "#c47700";
    ctx.fillText(val.toFixed(2), g.padL + 4, my - 4);

    tip.style.display = "block";
    tip.innerHTML = `<span class="amber">${esc(fmtBarTime(c.t, g.interval))}</span> &nbsp; O ${c.o.toFixed(2)} H ${c.h.toFixed(2)} L ${c.l.toFixed(2)} C <b class="${c.c >= c.o ? "up" : "down"}">${c.c.toFixed(2)}</b>`;
    const left = Math.min(g.w - 330, Math.max(8, mx + 12));
    tip.style.left = left + "px";
    tip.style.top = Math.max(6, my - 28) + "px";
  });
  canvas.addEventListener("mouseleave", () => {
    tip.style.display = "none";
    if (EW_CANDLES.length) {
      drawEWChart(EW_CANDLES, EW_INTERVAL);
      setEWReadout(EW_CANDLES[EW_CANDLES.length - 1]);
    }
  });
  window.addEventListener("resize", () => {
    if (EW_CANDLES.length) drawEWChart(EW_CANDLES, EW_INTERVAL);
  });
}

function setupFnBar() {
  const links = document.querySelectorAll(".fnbar .fn");
  links.forEach((a) => a.addEventListener("click", () => {
    links.forEach((x) => x.classList.remove("active"));
    a.classList.add("active");
    const target = document.querySelector(a.getAttribute("href"));
    if (target) {
      target.classList.add("flash");
      setTimeout(() => target.classList.remove("flash"), 900);
    }
  }));
}

tickClock();
setInterval(tickClock, 1000);
setupFnBar();
setupChartInteractions();
loadMarketTop10();
loadEqualWeightKline();
setInterval(loadMarketTop10, 120000);
setInterval(loadEqualWeightKline, 180000);

refreshAll();
setInterval(refreshAll, 15000);
