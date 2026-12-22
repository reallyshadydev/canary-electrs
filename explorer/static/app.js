"use strict";
// Canary Explorer front end. Hash routes: #/ (overview), #/blocks[/<start>],
// #/block/<h|hash>, #/tx/<id>, #/txs, #/address/<addr>, #/mempool, #/miners,
// #/rich, #/charts, #/canary, #/api. Untrusted text is escaped before use.

const main = document.getElementById("main");
const FEATHERS = 100000000n;
const SVGNS = "http://www.w3.org/2000/svg";
let refreshTimer = null;
let labels = {};
let afterRender = [];

// ---------- formatting ----------

function esc(value) {
  return String(value ?? "").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));
}

function coin(feathers, sign) {
  if (feathers === null || feathers === undefined) return "—";
  let n = BigInt(feathers);
  const neg = n < 0n;
  if (neg) n = -n;
  const whole = n / FEATHERS;
  const frac = (n % FEATHERS).toString().padStart(8, "0").replace(/0+$/, "");
  const text = whole.toLocaleString("en-US") + (frac ? "." + frac : "");
  if (sign) return (neg ? "−" : "+") + text;
  return (neg ? "−" : "") + text;
}

function coinShort(feathers) {
  if (feathers === null || feathers === undefined) return "—";
  const v = Number(BigInt(feathers)) / 1e8;
  return num(v, v < 100 ? 4 : 2);
}

function num(v, digits = 0) {
  if (v === null || v === undefined || Number.isNaN(v)) return "—";
  return Number(v).toLocaleString("en-US", { maximumFractionDigits: digits });
}

function compact(v) {
  if (v === null || v === undefined) return "—";
  const n = Number(v);
  const units = [[1e18, "E"], [1e15, "P"], [1e12, "T"], [1e9, "G"], [1e6, "M"], [1e3, "k"]];
  for (const [size, unit] of units) if (Math.abs(n) >= size) return (n / size).toLocaleString("en-US", { maximumFractionDigits: n / size >= 100 ? 0 : 2 }) + unit;
  return n.toLocaleString("en-US", { maximumFractionDigits: 2 });
}

function pct(v, digits = 2) {
  return (v * 100).toLocaleString("en-US", { maximumFractionDigits: digits }) + "%";
}

function ms(t) {
  if (t === null || t === undefined) return null;
  return t > 1e12 ? t : t * 1000;
}

function duration(msValue) {
  if (msValue === null || msValue === undefined) return "—";
  let s = Math.round(msValue / 1000);
  if (s < 60) return s + "s";
  const m = Math.floor(s / 60);
  s %= 60;
  if (m < 60) return m + "m " + String(s).padStart(2, "0") + "s";
  const h = Math.floor(m / 60);
  if (h < 48) return h + "h " + (m % 60) + "m";
  return Math.floor(h / 24) + "d " + (h % 24) + "h";
}

function ago(t) {
  const m = ms(t);
  if (m === null) return "—";
  return duration(Math.max(0, Date.now() - m)).replace(/ \d+s$/, "") + " ago";
}

function when(t) {
  const m = ms(t);
  if (m === null) return "—";
  return new Date(m).toLocaleString() + " (" + ago(t) + ")";
}

function day(t) {
  return new Date(t).toLocaleDateString(undefined, { month: "short", day: "numeric", year: "numeric", timeZone: "UTC" });
}

function bytes(n) {
  if (n === null || n === undefined) return "—";
  if (n < 1024) return n + " B";
  if (n < 1048576) return (n / 1024).toFixed(1) + " kB";
  return (n / 1048576).toFixed(2) + " MB";
}

function short(hash, n = 10) {
  const h = String(hash ?? "");
  return h.length > 2 * n + 1 ? h.slice(0, n) + "…" + h.slice(-n) : h;
}

const link = {
  block: (h, label) => `<a href="#/block/${encodeURIComponent(h)}">${esc(label ?? h)}</a>`,
  tx: (id, label) => `<a class="mono" href="#/tx/${encodeURIComponent(id)}" title="${esc(id)}">${esc(label ?? short(id))}</a>`,
  addr: (a, label) => {
    if (!a) return `<span class="muted">no address</span>`;
    const name = labels[a];
    return `<a class="mono" href="#/address/${encodeURIComponent(a)}" title="${esc(a)}">${esc(label ?? a)}</a>${name ? `<span class="label-pill">${esc(name)}</span>` : ""}`;
  },
};

// ---------- data ----------

async function api(path) {
  const res = await fetch("api/" + path, { headers: { Accept: "application/json" } });
  let body = null;
  try { body = await res.json(); } catch (e) { /* not json */ }
  if (!res.ok) throw new Error((body && body.error) || "request failed (" + res.status + ")");
  return body;
}

// Widths come from data-w after the HTML is in place (the CSP allows no inline styles).
function show(html) {
  main.innerHTML = html;
  for (const el of main.querySelectorAll("[data-w]")) el.style.width = Math.max(0, Math.min(100, Number(el.dataset.w))) + "%";
  const jobs = afterRender;
  afterRender = [];
  for (const job of jobs) job();
}

function later(fn) { afterRender.push(fn); }

function fail(err) {
  afterRender = [];
  show(`<div class="err"><strong>Not found or unavailable.</strong><br><span class="muted">${esc(err.message)}</span></div>`);
}

function outputLabel(o) {
  if (o.address) return link.addr(o.address, short(o.address, 14));
  const kind = (o.script && o.script.kind) || o.kind || "output";
  if (kind === "note" && o.script && o.script.text) return `<span class="pill">note</span> <span class="note">${esc(o.script.text)}</span>`;
  if (kind === "treasury" && o.script && o.script.treasury) return `<span class="pill">${esc(o.script.treasury)} treasury</span>`;
  return `<span class="pill">${esc(kind)}</span>`;
}

function minerCell(a) {
  return a ? link.addr(a, short(a, 9)) : '<span class="muted">—</span>';
}

// ---------- charts ----------
// points: [{x, y}] in order. opts: {kind: "line"|"bar", fmt(y), xfmt(point),
// xTick(point), tickFmt(y), ref: {value, label}, step, area, name}

function niceTicks(max, count = 4) {
  if (!(max > 0)) return [0, 1];
  const raw = max / count;
  const mag = Math.pow(10, Math.floor(Math.log10(raw)));
  const step = [1, 2, 2.5, 5, 10].map((m) => m * mag).find((s) => s >= raw);
  const ticks = [];
  for (let v = 0; v <= max + step * 0.001; v += step) ticks.push(Number(v.toPrecision(12)));
  if (ticks[ticks.length - 1] < max) ticks.push(Number((ticks[ticks.length - 1] + step).toPrecision(12)));
  return ticks;
}

function svgEl(name, attrs, parent) {
  const el = document.createElementNS(SVGNS, name);
  for (const [k, v] of Object.entries(attrs || {})) el.setAttribute(k, v);
  if (parent) parent.appendChild(el);
  return el;
}

function drawChart(host, points, opts) {
  host.textContent = "";
  host.classList.add("chart");
  if (!points.length) {
    host.innerHTML = '<p class="muted">No data yet.</p>';
    return;
  }
  const W = Math.max(280, host.clientWidth || 600);
  const H = opts.height || 220;
  const m = { l: 52, r: 12, t: 10, b: 24 };
  const iw = W - m.l - m.r;
  const ih = H - m.t - m.b;
  const ys = points.map((p) => p.y).filter((v) => v !== null && v !== undefined);
  const max = Math.max(0, ...ys, opts.ref ? opts.ref.value : 0);
  const ticks = niceTicks(max * 1.05);
  const top = ticks[ticks.length - 1] || 1;
  const n = points.length;
  const band = iw / n;
  const xAt = (i) => (opts.kind === "bar" ? m.l + band * i + band / 2 : m.l + (n === 1 ? iw / 2 : (iw * i) / (n - 1)));
  const yAt = (v) => m.t + ih - (ih * v) / top;

  const svg = svgEl("svg", { viewBox: `0 0 ${W} ${H}`, role: "img", "aria-label": opts.title || "chart" }, host);
  const grid = svgEl("g", { class: "grid" }, svg);
  for (const t of ticks) {
    const y = yAt(t);
    svgEl("line", { x1: m.l, x2: W - m.r, y1: y, y2: y }, grid);
    const label = svgEl("text", { class: "tick", x: m.l - 8, y: y + 4, "text-anchor": "end" }, svg);
    label.textContent = (opts.tickFmt || compact)(t);
  }
  svgEl("line", { class: "baseline", x1: m.l, x2: W - m.r, y1: yAt(0), y2: yAt(0) }, svg);
  for (const i of [0, Math.floor((n - 1) / 2), n - 1].filter((v, k, a) => a.indexOf(v) === k)) {
    const label = svgEl("text", { class: "tick", x: xAt(i), y: H - 6, "text-anchor": n === 1 ? "middle" : i === 0 ? "start" : i === n - 1 ? "end" : "middle" }, svg);
    label.textContent = opts.xTick ? opts.xTick(points[i]) : String(points[i].x);
  }

  if (opts.kind === "bar") {
    const w = Math.max(1, Math.min(24, band - 2));
    const r = Math.min(4, w / 2);
    points.forEach((p, i) => {
      if (!p.y) return;
      const x = xAt(i) - w / 2;
      const y = yAt(p.y);
      const rr = Math.min(r, yAt(0) - y);
      // rounded data end, square at the baseline
      const d = `M${x},${yAt(0)} V${y + rr} Q${x},${y} ${x + rr},${y} H${x + w - rr} Q${x + w},${y} ${x + w},${y + rr} V${yAt(0)} Z`;
      svgEl("path", { class: "bar", d, "data-i": i }, svg);
    });
  } else {
    let d = "";
    let started = false;
    let firstX = null;
    let lastX = null;
    points.forEach((p, i) => {
      if (p.y === null || p.y === undefined) return;
      const x = xAt(i);
      const y = yAt(p.y);
      if (!started) { d += `M${x},${y}`; started = true; firstX = x; }
      else if (opts.step) d += `H${x}V${y}`;
      else d += `L${x},${y}`;
      lastX = x;
    });
    if (started && opts.area !== false) svgEl("path", { class: "area", d: d + `L${lastX},${yAt(0)}L${firstX},${yAt(0)}Z` }, svg);
    if (started) svgEl("path", { class: "line", d }, svg);
  }

  if (opts.ref) {
    const y = yAt(opts.ref.value);
    svgEl("line", { class: "ref", x1: m.l, x2: W - m.r, y1: y, y2: y }, svg);
    const t = svgEl("text", { class: "ref-label", x: W - m.r, y: y - 5, "text-anchor": "end" }, svg);
    t.textContent = opts.ref.label;
  }

  // Hover layer: the crosshair snaps to the nearest point; arrow keys move it.
  const cross = svgEl("line", { class: "cross", y1: m.t, y2: m.t + ih, visibility: "hidden" }, svg);
  const dot = svgEl("circle", { class: "dot", r: 4, visibility: "hidden" }, svg);
  const hit = svgEl("rect", { class: "hit", x: m.l, y: 0, width: iw, height: H, tabindex: 0 }, svg);
  const tip = document.createElement("div");
  tip.className = "tip";
  host.appendChild(tip);
  let current = -1;
  const showAt = (i) => {
    current = Math.max(0, Math.min(n - 1, i));
    const p = points[current];
    const x = xAt(current);
    cross.setAttribute("x1", x);
    cross.setAttribute("x2", x);
    cross.setAttribute("visibility", "visible");
    if (p.y !== null && p.y !== undefined && opts.kind !== "bar") {
      dot.setAttribute("cx", x);
      dot.setAttribute("cy", yAt(p.y));
      dot.setAttribute("visibility", "visible");
    } else dot.setAttribute("visibility", "hidden");
    for (const b of svg.querySelectorAll(".bar.hot")) b.classList.remove("hot");
    const bar = svg.querySelector(`.bar[data-i="${current}"]`);
    if (bar) bar.classList.add("hot");
    tip.textContent = "";
    const strong = document.createElement("strong");
    strong.textContent = p.y === null || p.y === undefined ? "—" : opts.fmt(p.y);
    const k = document.createElement("div");
    k.className = "k";
    k.textContent = opts.xfmt ? opts.xfmt(p) : String(p.x);
    tip.append(strong, k);
    tip.style.display = "block";
    const left = (x * host.clientWidth) / W;
    const tw = tip.offsetWidth;
    tip.style.left = Math.max(0, Math.min(host.clientWidth - tw, left - tw / 2)) + "px";
    tip.style.top = "-8px";
  };
  const hide = () => {
    cross.setAttribute("visibility", "hidden");
    dot.setAttribute("visibility", "hidden");
    for (const b of svg.querySelectorAll(".bar.hot")) b.classList.remove("hot");
    tip.style.display = "none";
  };
  hit.addEventListener("pointermove", (e) => {
    const box = svg.getBoundingClientRect();
    const x = ((e.clientX - box.left) / box.width) * W;
    const i = opts.kind === "bar" ? Math.floor((x - m.l) / band) : Math.round(((x - m.l) / iw) * (n - 1));
    showAt(i);
  });
  hit.addEventListener("pointerleave", hide);
  hit.addEventListener("focus", () => showAt(current < 0 ? n - 1 : current));
  hit.addEventListener("blur", hide);
  hit.addEventListener("keydown", (e) => {
    if (e.key === "ArrowLeft") { showAt(current - 1); e.preventDefault(); }
    if (e.key === "ArrowRight") { showAt(current + 1); e.preventDefault(); }
  });
}

function chartPanel(id, title, sub, now, rows, colHead) {
  const table = rows
    ? `<details class="table-view"><summary>Show table</summary><div class="scroll"><table><thead><tr><th>${esc(colHead[0])}</th><th class="num">${esc(colHead[1])}</th></tr></thead><tbody>${rows}</tbody></table></div></details>`
    : "";
  return `<div class="panel viz"><div class="chart-head"><h2>${esc(title)}</h2>${now ? `<span class="now">${esc(now)}</span>` : ""}</div>
    <p class="chart-sub">${esc(sub)}</p><div id="${id}"></div>${table}</div>`;
}

function tableRows(points, xfmt, fmt) {
  return points.slice().reverse().map((p) => `<tr><td>${esc(xfmt(p))}</td><td class="num">${esc(p.y === null || p.y === undefined ? "—" : fmt(p.y))}</td></tr>`).join("");
}

let resizeJobs = [];
let resizeTimer = null;
window.addEventListener("resize", () => {
  clearTimeout(resizeTimer);
  resizeTimer = setTimeout(() => resizeJobs.forEach((job) => job()), 150);
});

// Queues a chart; it is drawn once show() has put its container in the page.
function chart(id, points, opts) {
  later(() => {
    const host = document.getElementById(id);
    if (!host) return;
    const draw = () => document.body.contains(host) && drawChart(host, points, opts);
    draw();
    resizeJobs.push(draw);
  });
}

// ---------- pages ----------

async function home() {
  const [o, blocks, txs, series] = await Promise.all([
    api("overview"), api("blocks"), api("txs"), api("chart?kind=blocks&count=200"),
  ]);
  const node = o.node || {};
  const w100 = o.windows.last_100;
  const w24 = o.windows.last_24h;
  const issued = BigInt(o.supply.issued);
  const cap = BigInt(o.supply.main_cap);
  const supply = node.supply || null;
  const ladder = node.ladder || null;
  const bounty = (node.honeypots || []).reduce((s, h) => s + BigInt(h.feathers || 0), 0n);
  const spacing = o.target_spacing_ms;
  const etaMs = o.halving.blocks_left * (w100.avg_interval_ms || spacing);
  const status = ladder ? ladder.status : null;

  const blockRows = blocks.blocks.slice(0, 10).map((b) => `<tr>
      <td>${link.block(b.height, b.height.toLocaleString("en-US"))}</td>
      <td>${esc(ago(b.time))}</td>
      <td class="num">${b.tx_count}</td>
      <td>${minerCell(b.miner)}</td>
      <td class="num">${esc(coinShort(b.reward))}</td></tr>`).join("");
  const txRows = txs.txs.slice(0, 10).map((t) => `<tr>
      <td>${link.tx(t.txid, short(t.txid, 6))}</td>
      <td>${esc(ago(t.time))}</td>
      <td class="num">${esc(coinShort(t.total_out))}</td>
      <td class="num">${t.fee === null ? "—" : esc(coin(t.fee))}</td></tr>`).join("");

  const interval = series.rows.map((r) => ({ x: r[0], y: r[2] / 60000 }));
  const diff = series.rows.map((r) => ({ x: r[0], y: r[3] }));
  const blockX = { xfmt: (p) => "block " + p.x.toLocaleString("en-US"), xTick: (p) => p.x.toLocaleString("en-US") };
  chart("c-int", interval, { kind: "line", fmt: (v) => duration(v * 60000), tickFmt: (v) => v + "m", ref: { value: spacing / 60000, label: "target " + duration(spacing) }, area: false, ...blockX });
  chart("c-diff", diff, { kind: "line", fmt: (v) => "1 in " + compact(v), ...blockX });

  show(`
    <h1>Canary network</h1>
    <p class="lead">Live state of the Canary ${esc(o.network)} chain: post-quantum signatures, lattice proof-of-work and a built-in quantum alarm.${o.explorer_ready ? "" : " Block statistics are still being filled in, so some figures are partial."}</p>
    <div class="tiles hero">
      <div class="tile"><div class="k">Block height</div><div class="v">${link.block(o.height, o.height.toLocaleString("en-US"))}</div><div class="s">last block ${esc(ago(o.time))}</div></div>
      <div class="tile"><div class="k">Network hashrate</div><div class="v">${esc(node.hashrate ? node.hashrate.display : "—")}</div><div class="s">lottery tickets per second${node.hashrate && node.hashrate.stale ? " · idle" : ""}</div></div>
      <div class="tile"><div class="k">Difficulty</div><div class="v">1 in ${esc(compact(Number(o.difficulty)))}</div><div class="s">tickets per block · dimension ${o.dimension}</div></div>
      <div class="tile"><div class="k">Average block time</div><div class="v">${esc(duration(w100.avg_interval_ms))}</div><div class="s">last 100 blocks · target ${esc(duration(spacing))}</div></div>
    </div>
    <div class="tiles">
      <div class="tile"><div class="k">Block reward</div><div class="v">${esc(coinShort(o.reward.next_subsidy))}</div><div class="s">${esc(coinShort(o.reward.winner))} miner · ${esc(coinShort(o.reward.bounty))} bounty · ${esc(coinShort(o.reward.ladder))} ladder</div></div>
      <div class="tile"><div class="k">Next halving</div><div class="v">${o.halving.blocks_left.toLocaleString("en-US")}</div><div class="s">blocks, at ${o.halving.next_height.toLocaleString("en-US")} · about ${esc(new Date(Date.now() + etaMs).toLocaleDateString(undefined, { year: "numeric", month: "short" }))}</div></div>
      <div class="tile"><div class="k">Coins issued</div><div class="v">${esc(compact(Number(issued) / 1e8))}</div><div class="s">${esc(pct(Number(issued) / Number(cap), 3))} of the ${esc(compact(Number(cap) / 1e8))} main supply, plus a tail</div></div>
      <div class="tile"><div class="k">Circulating</div><div class="v">${supply ? esc(compact(supply.circulating_feathers / 1e8)) : "—"}</div><div class="s">${supply ? `spendable now · ${esc(compact(supply.immature_feathers / 1e8))} maturing` : "spendable now"}</div></div>
      <div class="tile"><div class="k">Transactions</div><div class="v"><a href="#/txs">${o.totals.txs.toLocaleString("en-US")}</a></div><div class="s">${w24.txs.toLocaleString("en-US")} in the last 24 h · ${w24.blocks} blocks</div></div>
      <div class="tile"><div class="k">Mempool</div><div class="v"><a href="#/mempool">${o.mempool.count} tx</a></div><div class="s">${esc(bytes(o.mempool.bytes))} waiting</div></div>
      <div class="tile"><div class="k">Canary alarm</div><div class="v">${status ? `<a href="#/canary"><span class="status ${esc(status)}">${esc(status[0].toUpperCase() + status.slice(1))}</span></a>` : "—"}</div><div class="s">${ladder ? `signing with ${esc(ladder.active)}` : ""}</div></div>
      <div class="tile"><div class="k">Quantum bounties</div><div class="v">${node.honeypots ? esc(compact(Number(bounty) / 1e8)) : "—"}</div><div class="s">CANARY in ${(node.honeypots || []).length} honeypots</div></div>
    </div>
    <div class="charts-grid stack">
      ${chartPanel("c-int", "Block time", "Minutes between blocks, last 200 blocks", duration(w100.avg_interval_ms) + " avg")}
      ${chartPanel("c-diff", "Difficulty", "Expected lottery tickets per block, last 200 blocks", "1 in " + compact(Number(o.difficulty)))}
    </div>
    <div class="grid2 stack">
      <div class="panel"><div class="section-title"><h2>Latest blocks</h2><a href="#/blocks">All blocks →</a></div><div class="scroll"><table>
        <thead><tr><th>Height</th><th>Time</th><th class="num">Txs</th><th>Paid to</th><th class="num">Reward</th></tr></thead>
        <tbody>${blockRows}</tbody></table></div></div>
      <div class="panel"><div class="section-title"><h2>Latest transactions</h2><a href="#/txs">All transactions →</a></div>${txRows ? `<div class="scroll"><table>
        <thead><tr><th>Transaction</th><th>Time</th><th class="num">Amount</th><th class="num">Fee</th></tr></thead>
        <tbody>${txRows}</tbody></table></div>` : '<p class="muted">No transactions yet besides block rewards.</p>'}</div>
    </div>`);
  refreshTimer = setTimeout(route, 30000);
}

async function blockList(start) {
  const data = await api(start === undefined ? "blocks" : "blocks?start=" + encodeURIComponent(start));
  const rows = data.blocks.map((b) => `<tr><td>${link.block(b.height, b.height.toLocaleString("en-US"))}</td><td>${esc(when(b.time))}</td><td class="num">${b.tx_count}</td><td class="num">${esc(bytes(b.size))}</td><td class="num">${b.dimension}</td><td>${minerCell(b.miner)}</td><td class="num">${esc(coinShort(b.reward))}</td></tr>`).join("");
  const last = data.blocks.length ? data.blocks[data.blocks.length - 1].height : 0;
  const first = data.blocks.length ? data.blocks[0].height : 0;
  show(`<h1>Blocks</h1><p class="lead">Blocks ${last.toLocaleString("en-US")} to ${first.toLocaleString("en-US")}; the chain tip is ${data.tip.toLocaleString("en-US")}.</p>
    <div class="nav">${first < data.tip ? `<a class="btn ghost" href="#/blocks">Newest</a><a class="btn ghost" href="#/blocks/${Math.min(data.tip, first + 15)}">Newer</a>` : ""}${last > 0 ? `<a class="btn ghost" href="#/blocks/${last - 1}">Older</a>` : ""}</div>
    <div class="panel scroll"><table><thead><tr><th>Height</th><th>Time</th><th class="num">Txs</th><th class="num">Size</th><th class="num">Dim</th><th>Paid to</th><th class="num">Reward</th></tr></thead><tbody>${rows}</tbody></table></div>`);
  if (start === undefined) refreshTimer = setTimeout(route, 30000);
}

async function block(ref) {
  const b = await api("block/" + encodeURIComponent(ref));
  const txs = b.txs.map((t) => `<tr>
      <td>${link.tx(t.txid)} ${t.coinbase ? '<span class="pill warn">coinbase</span>' : ""}</td>
      <td>${t.outputs.map(outputLabel).join("<br>")}${t.output_count > t.outputs.length ? `<br><span class="muted">+${t.output_count - t.outputs.length} more</span>` : ""}</td>
      <td class="num">${t.outputs.map((o) => esc(coin(o.value))).join("<br>")}</td></tr>`).join("");
  show(`<h1>Block ${b.height.toLocaleString("en-US")}</h1><p class="sub">${esc(b.hash)}</p>
    <div class="nav">${b.previous ? link.block(b.height - 1, "← Previous") : ""} ${b.next ? link.block(b.height + 1, "Next →") : ""}</div>
    <div class="panel"><div class="kv">
      <div class="k">Confirmations</div><div class="v">${b.confirmations.toLocaleString("en-US")}</div>
      <div class="k">Time</div><div class="v">${esc(when(b.time))}</div>
      <div class="k">Paid to</div><div class="v">${minerCell(b.miner)}</div>
      <div class="k">Transactions</div><div class="v">${b.tx_count}</div>
      <div class="k">Size</div><div class="v">${esc(bytes(b.size))}</div>
      <div class="k">Reward</div><div class="v">${esc(coin(b.reward))} CANARY${b.fees ? ` <span class="muted">(includes ${esc(coin(b.fees))} in fees)</span>` : ""}</div>
      <div class="k">Difficulty</div><div class="v">1 in ${esc(Number(b.difficulty).toLocaleString("en-US"))} tickets</div>
      <div class="k">Lattice dimension</div><div class="v">${b.dimension} (f ${b.f_millis / 1000}, vector ${b.vector_len})</div>
      <div class="k">Nonce</div><div class="v mono">${esc(b.nonce)}</div>
      <div class="k">Lottery target</div><div class="v mono">${esc(b.lottery_target)}</div>
      <div class="k">Merkle root</div><div class="v mono">${esc(b.merkle)}</div>
      <div class="k">Witness root</div><div class="v mono">${esc(b.witness_root)}</div>
      <div class="k">UTXO root</div><div class="v mono">${esc(b.utxo_root)}</div>
      <div class="k">Previous</div><div class="v mono">${b.previous ? link.block(b.previous) : "—"}</div>
    </div></div>
    <div class="panel"><h2>Transactions${b.txs_shown < b.tx_count ? ` (first ${b.txs_shown} of ${b.tx_count})` : ""}</h2>
      <div class="scroll"><table><thead><tr><th>Transaction</th><th>Outputs</th><th class="num">Amount</th></tr></thead><tbody>${txs}</tbody></table></div></div>`);
}

async function txList(offset) {
  const d = await api("txs?offset=" + offset);
  const rows = d.txs.map((t) => `<tr><td>${link.tx(t.txid)}</td><td>${link.block(t.height, t.height.toLocaleString("en-US"))}</td><td>${esc(ago(t.time))}</td><td class="num">${t.inputs} → ${t.outputs}</td><td>${minerCell(t.to)}</td><td class="num">${esc(coin(t.total_out))}</td><td class="num">${t.fee === null ? "—" : esc(coin(t.fee))}</td></tr>`).join("");
  const next = offset + d.txs.length;
  show(`<h1>Transactions</h1><p class="lead">${d.total.toLocaleString("en-US")} confirmed transactions, not counting block rewards, newest first. Unconfirmed ones are in the <a href="#/mempool">mempool</a>.</p>
    ${d.txs.length ? `<div class="panel scroll"><table><thead><tr><th>Transaction</th><th>Block</th><th>Time</th><th class="num">In → out</th><th>First output to</th><th class="num">Amount</th><th class="num">Fee</th></tr></thead><tbody>${rows}</tbody></table></div>` : '<div class="panel"><p class="muted">No transactions here.</p></div>'}
    <div class="nav">${offset > 0 ? `<a class="btn ghost" href="#/txs?offset=${Math.max(0, offset - 25)}">Newer</a>` : ""}${next < d.total ? `<a class="btn ghost" href="#/txs?offset=${next}">Older</a>` : ""}</div>`);
  if (offset === 0) refreshTimer = setTimeout(route, 30000);
}

async function tx(id) {
  const t = await api("tx/" + encodeURIComponent(id));
  const status = t.mempool
    ? '<span class="pill warn">unconfirmed</span>'
    : `<span class="pill good">${t.confirmations.toLocaleString("en-US")} confirmations</span>`;
  const ins = t.coinbase
    ? '<div class="row"><span class="pill warn">coinbase</span><span class="amt muted">new coins</span></div>'
    : t.inputs.map((i) => `<div class="row"><div><div class="addr">${link.addr(i.address)}</div><div class="small">${link.tx(i.txid, short(i.txid, 8) + ":" + i.vout)}${i.witness && i.witness.scheme ? " · " + esc(i.witness.scheme) : ""}</div></div><div class="amt">${esc(coin(i.value))}</div></div>`).join("");
  const outs = t.outputs.map((o) => `<div class="row"><div><div class="addr">${outputLabel(o)}</div><div class="small">#${o.n}${o.script && o.script.scheme ? " · " + esc(o.script.scheme) : ""} · ${o.spent ? "spent in " + link.tx(o.spent.txid, short(o.spent.txid, 8)) : o.address ? "unspent" : "unspendable"}</div></div><div class="amt">${esc(coin(o.value))}</div></div>`).join("");
  show(`<h1>Transaction</h1><p class="sub">${esc(t.txid)}</p>
    <div class="panel"><div class="kv">
      <div class="k">Status</div><div class="v">${status}</div>
      <div class="k">Block</div><div class="v">${t.height !== null ? link.block(t.height, t.height.toLocaleString("en-US")) : "—"}</div>
      <div class="k">Time</div><div class="v">${esc(when(t.time))}</div>
      <div class="k">Amount</div><div class="v">${esc(coin(t.total_out))} CANARY</div>
      <div class="k">Fee</div><div class="v">${t.coinbase ? "—" : esc(coin(t.fee))}${t.fee !== null && !t.coinbase ? ` <span class="muted">(${(t.fee / t.size).toFixed(2)} feathers/byte)</span>` : ""}</div>
      <div class="k">Size</div><div class="v">${esc(bytes(t.size))}</div>
    </div></div>
    <div class="panel io"><div><h2>Inputs (${t.coinbase ? 0 : t.inputs.length})</h2>${ins}</div><div class="arrow">→</div><div><h2>Outputs (${t.outputs.length})</h2>${outs}</div></div>`);
}

async function address(addr, offset) {
  const a = await api("address/" + encodeURIComponent(addr) + "?offset=" + offset);
  const rows = a.txs.map((t) => `<tr><td>${link.tx(t.txid)}</td><td>${t.height > 0 ? link.block(t.height, t.height.toLocaleString("en-US")) : '<span class="pill warn">unconfirmed</span>'}</td><td>${esc(ago(t.time))}</td><td class="num ${t.delta >= 0 ? "pos" : "neg"}">${esc(coin(t.delta, true))}</td></tr>`).join("");
  const next = offset + a.txs.length;
  const name = labels[a.address];
  show(`<h1>Address${name ? ` <span class="label-pill">${esc(name)}</span>` : ""}</h1><p class="sub">${esc(a.address)}</p>
    <div class="tiles">
      <div class="tile"><div class="k">Balance</div><div class="v">${esc(coin(a.balance))}</div></div>
      ${a.unconfirmed ? `<div class="tile"><div class="k">Unconfirmed</div><div class="v">${esc(coin(a.unconfirmed, true))}</div></div>` : ""}
      <div class="tile"><div class="k">Received</div><div class="v">${esc(coin(a.received))}</div></div>
      <div class="tile"><div class="k">Transactions</div><div class="v">${a.tx_count.toLocaleString("en-US")}</div></div>
      <div class="tile"><div class="k">Unspent outputs</div><div class="v">${a.utxo_count.toLocaleString("en-US")}</div></div>
    </div>
    <div class="panel"><h2>Transactions ${a.tx_count ? `${offset + 1}–${next} of ${a.tx_count.toLocaleString("en-US")}` : ""}</h2>
      ${a.tx_count ? `<div class="scroll"><table><thead><tr><th>Transaction</th><th>Block</th><th>Time</th><th class="num">Change</th></tr></thead><tbody>${rows}</tbody></table></div>` : '<p class="muted">No transactions yet.</p>'}
      <div class="nav bottom">${offset > 0 ? `<a class="btn ghost" href="#/address/${encodeURIComponent(a.address)}?offset=${Math.max(0, offset - 25)}">Newer</a>` : ""}${next < a.tx_count ? `<a class="btn ghost" href="#/address/${encodeURIComponent(a.address)}?offset=${next}">Older</a>` : ""}</div>
    </div>`);
}

async function mempool() {
  const m = await api("mempool");
  const rows = m.txs.map((t) => `<tr><td>${link.tx(t.txid)}</td><td class="num">${esc(bytes(t.size))}</td><td class="num">${esc(coin(t.total_out))}</td><td class="num">${t.fee === null ? "—" : esc(coin(t.fee))}</td><td class="num">${t.fee === null ? "—" : (t.fee / t.size).toFixed(2)}</td></tr>`).join("");
  show(`<h1>Mempool</h1><p class="lead">${m.count} unconfirmed transaction(s), ${esc(bytes(m.bytes))}, highest fee rate first. This page refreshes every 10 seconds.</p>
    ${m.count ? `<div class="panel scroll"><table><thead><tr><th>Transaction</th><th class="num">Size</th><th class="num">Amount</th><th class="num">Fee</th><th class="num">Feathers/byte</th></tr></thead><tbody>${rows}</tbody></table></div>` : '<div class="panel"><p class="muted">Nothing waiting: every transaction is in a block.</p></div>'}`);
  refreshTimer = setTimeout(route, 10000);
}

async function miners(windowParam) {
  const win = ["100", "1000", "10000", "0"].includes(windowParam) ? windowParam : "1000";
  const d = await api("miners?window=" + win);
  const seg = [["100", "Last 100"], ["1000", "Last 1,000"], ["10000", "Last 10,000"], ["0", "All"]]
    .map(([v, l]) => `<a class="${v === win ? "on" : ""}" href="#/miners?window=${v}">${l}</a>`).join("");
  const top = d.miners.slice(0, 10);
  const maxShare = top.length ? top[0].share : 1;
  const bars = top.map((m) => `<div class="hbar-row"><div class="who" title="${esc(m.address || "")}">${m.address ? (labels[m.address] ? `<span class="label-pill">${esc(labels[m.address])}</span>` : esc(short(m.address, 9))) : "no address"}</div>
      <div class="hbar viz"><span data-w="${(m.share / maxShare) * 100}" title="${esc(m.blocks + " blocks")}"></span></div><div class="pct">${esc(pct(m.share, 1))}</div></div>`).join("");
  const rows = d.miners.map((m, i) => `<tr><td class="num">${i + 1}</td><td>${minerCell(m.address)}</td><td class="num">${m.blocks.toLocaleString("en-US")}</td><td class="num">${esc(pct(m.share, 2))}</td><td class="num">${esc(coinShort(m.reward))}</td><td>${link.block(m.last_height, m.last_height.toLocaleString("en-US"))}</td></tr>`).join("");
  show(`<h1>Miners</h1><p class="lead">Who received the block rewards, by payout address. A pool takes every block reward to its own address and pays its miners from there, so a pool is one row.</p>
    <div class="seg">${seg}</div>
    <div class="panel"><div class="section-title"><h2>Share of blocks ${d.from.toLocaleString("en-US")}–${d.to.toLocaleString("en-US")}</h2><span class="muted">${d.blocks.toLocaleString("en-US")} blocks</span></div>${bars || '<p class="muted">No blocks yet.</p>'}</div>
    <div class="panel scroll"><table><thead><tr><th class="num">#</th><th>Payout address</th><th class="num">Blocks</th><th class="num">Share</th><th class="num">Rewards</th><th>Last block</th></tr></thead><tbody>${rows}</tbody></table></div>`);
}

async function rich() {
  const d = await api("richlist");
  const rows = d.rows.map((r, i) => `<tr><td class="num">${i + 1}</td><td>${link.addr(r.address, short(r.address, 14))}</td><td class="num">${esc(coin(r.balance))}</td><td class="num">${esc(pct(r.share, 2))}</td><td class="num">${r.outputs.toLocaleString("en-US")}</td></tr>`).join("");
  show(`<h1>Rich list</h1><p class="lead">The ${d.rows.length} largest confirmed balances at block ${d.height.toLocaleString("en-US")}. ${d.holders.toLocaleString("en-US")} addresses hold ${esc(coinShort(d.total))} CANARY between them. Treasury and honeypot outputs have no address and are not listed; block rewards count here before they mature.</p>
    <div class="panel scroll"><table><thead><tr><th class="num">#</th><th>Address</th><th class="num">Balance</th><th class="num">Share</th><th class="num">Unspent outputs</th></tr></thead><tbody>${rows}</tbody></table></div>`);
}

async function charts(kind) {
  kind = kind === "blocks" ? "blocks" : "days";
  const [d, ov] = await Promise.all([api(kind === "blocks" ? "chart?kind=blocks&count=500" : "chart?kind=days"), api("overview")]);
  const seg = `<a class="${kind === "days" ? "on" : ""}" href="#/charts?kind=days">Per day, all time</a><a class="${kind === "blocks" ? "on" : ""}" href="#/charts?kind=blocks">Per block, last 500</a>`;
  const spacing = ov.target_spacing_ms;
  const col = (name) => d.columns.indexOf(name);
  let panels = "";
  const add = (id, title, sub, pts, opts, colHead) => {
    const lastY = pts.length ? pts[pts.length - 1].y : null;
    panels += chartPanel(id, title, sub, lastY === null || lastY === undefined ? null : opts.fmt(lastY), tableRows(pts, opts.xfmt, opts.fmt), colHead);
    chart(id, pts, opts);
  };
  if (kind === "days") {
    const X = (r) => ({ x: r[col("day")] });
    const xfmt = (p) => day(p.x);
    const xTick = (p) => new Date(p.x).toLocaleDateString(undefined, { month: "short", day: "numeric", timeZone: "UTC" });
    const rows = d.rows;
    const perDay = 86400000 / spacing;
    add("ch-blocks", "Blocks per day", "Blocks mined each UTC day; the dashed line is the target rate", rows.map((r) => ({ ...X(r), y: r[col("blocks")] })),
      { kind: "bar", fmt: (v) => num(v) + " blocks", xfmt, xTick, ref: { value: perDay, label: "target " + num(perDay) } }, ["Day", "Blocks"]);
    add("ch-txs", "Transactions per day", "Confirmed transactions, not counting block rewards", rows.map((r) => ({ ...X(r), y: r[col("txs")] })),
      { kind: "bar", fmt: (v) => num(v) + " tx", xfmt, xTick }, ["Day", "Transactions"]);
    add("ch-diff", "Average difficulty", "Expected lottery tickets per block, daily average", rows.map((r) => ({ ...X(r), y: r[col("difficulty")] })),
      { kind: "line", fmt: (v) => "1 in " + compact(v), xfmt, xTick }, ["Day", "Tickets per block"]);
    add("ch-vol", "Volume per day", "CANARY moved by transactions, change included", rows.map((r) => ({ ...X(r), y: r[col("volume")] / 1e8 })),
      { kind: "bar", fmt: (v) => num(v, 2) + " CANARY", xfmt, xTick }, ["Day", "CANARY"]);
    add("ch-fees", "Fees per day", "Transaction fees paid to miners", rows.map((r) => ({ ...X(r), y: r[col("fees")] / 1e8 })),
      { kind: "bar", fmt: (v) => num(v, 8) + " CANARY", xfmt, xTick, tickFmt: (v) => num(v, 6) }, ["Day", "CANARY"]);
    add("ch-dim", "Highest lattice dimension", "Largest lattice dimension solved in a block that day", rows.map((r) => ({ ...X(r), y: r[col("max_dimension")] })),
      { kind: "line", fmt: (v) => "dimension " + num(v), xfmt, xTick, step: true, area: false }, ["Day", "Dimension"]);
  } else {
    const X = (r) => ({ x: r[col("height")] });
    const xfmt = (p) => "block " + p.x.toLocaleString("en-US");
    const xTick = (p) => p.x.toLocaleString("en-US");
    const rows = d.rows;
    add("ch-int", "Block time", "Minutes since the previous block", rows.map((r) => ({ ...X(r), y: r[col("interval_ms")] / 60000 })),
      { kind: "line", fmt: (v) => duration(v * 60000), xfmt, xTick, tickFmt: (v) => v + "m", ref: { value: spacing / 60000, label: "target " + duration(spacing) }, area: false }, ["Block", "Interval"]);
    add("ch-diff", "Difficulty", "Expected lottery tickets per block", rows.map((r) => ({ ...X(r), y: r[col("difficulty")] })),
      { kind: "line", fmt: (v) => "1 in " + compact(v), xfmt, xTick }, ["Block", "Tickets per block"]);
    add("ch-txs", "Transactions per block", "Not counting the block reward", rows.map((r) => ({ ...X(r), y: r[col("txs")] })),
      { kind: "bar", fmt: (v) => num(v) + " tx", xfmt, xTick }, ["Block", "Transactions"]);
    add("ch-size", "Block size", "Encoded block size", rows.map((r) => ({ ...X(r), y: r[col("size")] === null ? null : r[col("size")] / 1024 })),
      { kind: "line", fmt: (v) => num(v, 1) + " kB", xfmt, xTick, tickFmt: (v) => v + " kB" }, ["Block", "kB"]);
    add("ch-dim", "Lattice dimension", "Dimension of the lattice solved in each block", rows.map((r) => ({ ...X(r), y: r[col("dimension")] })),
      { kind: "line", fmt: (v) => "dimension " + num(v), xfmt, xTick, step: true, area: false }, ["Block", "Dimension"]);
  }
  show(`<h1>Charts</h1><p class="lead">Hover or tab onto a chart for exact values (arrow keys step through it); every chart also has a table view.</p><div class="seg">${seg}</div><div class="charts-grid">${panels}</div>`);
}

async function canary() {
  const o = await api("overview");
  const node = o.node;
  if (!node || !node.ladder) throw new Error("the alarm state is not available right now");
  const ladder = node.ladder;
  const solved = ladder.max_solved_dimension;
  const schemes = o.alarm.schemes.map((s) => {
    const active = s.scheme === ladder.active;
    const ratio = s.red_at ? solved / s.red_at : 0;
    const level = solved >= s.red_at ? "red" : solved >= s.amber_at ? "amber" : "green";
    return `<tr><td>${esc(s.scheme)}${active ? ' <span class="pill good">active</span>' : ""}</td><td class="num">${s.param_dimension.toLocaleString("en-US")}</td><td class="num">${s.amber_at.toLocaleString("en-US")}</td><td class="num">${s.red_at.toLocaleString("en-US")}</td>
      <td><div class="meter ${level}" title="${esc(pct(Math.min(1, ratio), 1))} of the way to red"><span data-w="${Math.min(100, ratio * 100)}"></span></div></td><td class="num">${esc(pct(Math.min(1, ratio), 1))}</td></tr>`;
  }).join("");
  const pots = node.honeypots.map((h) => `<tr><td>${esc(h.scheme)}</td><td class="num">${esc(coin(h.feathers))}</td><td class="mono">${h.fingerprint ? esc(short(h.fingerprint, 12)) : "—"}</td></tr>`).join("");
  const s = node.supply;
  const label = ladder.status[0].toUpperCase() + ladder.status.slice(1);
  show(`<h1>Canary alarm</h1>
    <p class="lead">Canary watches for progress against its post-quantum signatures. Miners solve lattice problems, and the largest lattice dimension ever solved is compared with each signature scheme's security parameter. Amber is an early warning; red starts a move to the next scheme within ${o.alarm.migration_window.toLocaleString("en-US")} blocks. Honeypot outputs hold bounties that anyone who breaks a scheme's key could take, which also trips the alarm.</p>
    <div class="tiles hero">
      <div class="tile"><div class="k">Status</div><div class="v"><span class="status ${esc(ladder.status)}">${esc(label)}</span></div><div class="s">${ladder.tripped ? "the active scheme's honeypot was spent" : "no honeypot spent"}</div></div>
      <div class="tile"><div class="k">Active signature scheme</div><div class="v">${esc(ladder.active)}</div><div class="s">${ladder.migration_deadline ? "migration due at block " + ladder.migration_deadline.toLocaleString("en-US") : "no migration scheduled"}</div></div>
      <div class="tile"><div class="k">Largest dimension solved</div><div class="v">${solved.toLocaleString("en-US")}</div><div class="s">the latest block solved dimension ${o.dimension}</div></div>
      <div class="tile"><div class="k">Bounties</div><div class="v">${esc(coinShort(node.honeypots.reduce((a, h) => a + BigInt(h.feathers || 0), 0n)))}</div><div class="s">CANARY in ${node.honeypots.length} honeypots</div></div>
    </div>
    <div class="panel"><h2>Thresholds per signature scheme</h2><p class="chart-sub">Amber at ${o.alarm.amber[0]}/${o.alarm.amber[1]} and red at ${o.alarm.red[0]}/${o.alarm.red[1]} of the scheme's lattice dimension. The bar shows how close the largest solved dimension (${solved}) is to red.</p>
      <div class="scroll"><table><thead><tr><th>Scheme</th><th class="num">Parameter dimension</th><th class="num">Amber at</th><th class="num">Red at</th><th>Progress to red</th><th class="num"></th></tr></thead><tbody>${schemes}</tbody></table></div></div>
    <div class="grid2 stack">
      <div class="panel"><h2>Honeypot bounties</h2><div class="scroll"><table><thead><tr><th>Scheme</th><th class="num">Bounty</th><th>Key fingerprint</th></tr></thead><tbody>${pots}</tbody></table></div></div>
      <div class="panel"><h2>Supply</h2><div class="kv">
        <div class="k">Circulating</div><div class="v">${esc(coin(s.circulating_feathers))}</div>
        <div class="k">Maturing rewards</div><div class="v">${esc(coin(s.immature_feathers))} <span class="muted">(${o.coinbase_maturity} blocks)</span></div>
        <div class="k">Ladder treasury</div><div class="v">${esc(coin(s.ladder_feathers))}</div>
        <div class="k">Burned</div><div class="v">${esc(coin(s.burned_feathers))}</div>
        <div class="k">Issued in total</div><div class="v">${esc(coin(o.supply.issued))}</div>
      </div></div>
    </div>`);
}

function apiPage() {
  const base = location.origin + location.pathname.replace(/[^/]*$/, "");
  const eps = [
    ["api/overview", "Chain summary: height, difficulty, reward, halving, supply, recent activity, mempool, alarm"],
    ["api/blocks?start=<height>", "15 blocks down from a height (newest without start)"],
    ["api/block/<height or hash>", "One block with header fields and transactions"],
    ["api/tx/<txid>", "One transaction with input addresses, fee and spenders"],
    ["api/txs?offset=<n>", "Confirmed transactions, newest first, 25 per page"],
    ["api/address/<address>?offset=<n>", "Balance, totals and history, 25 per page"],
    ["api/mempool", "Unconfirmed transactions, highest fee rate first"],
    ["api/miners?window=100|1000|10000|0", "Block rewards per payout address"],
    ["api/richlist", "Top 100 balances"],
    ["api/chart?kind=days|blocks&count=<n>", "Chart series per day or per block"],
    ["api/search?q=<text>", "What a height, hash, transaction id or address points to"],
  ];
  show(`<h1>API</h1><p class="lead">Everything on this site comes from a read-only JSON API. GET only, about 10 requests per second per visitor. Amounts are in feathers (100,000,000 per CANARY) and times in milliseconds since 1970.</p>
    <div class="panel scroll"><table><thead><tr><th>Endpoint</th><th>Returns</th></tr></thead><tbody>
    ${eps.map(([p, d]) => `<tr><td><code class="ep">${esc(base + p)}</code></td><td>${esc(d)}</td></tr>`).join("")}</tbody></table></div>
    <p class="muted">Wallets can also use the Electrum protocol through canary-electrs; see <a href="https://github.com/reallyshadydev/canary-electrs">the project page</a>.</p>`);
}

// ---------- routing ----------

const TAB_OF = { "": "home", block: "blocks", blocks: "blocks", tx: "txs", txs: "txs", address: "", mempool: "mempool", miners: "miners", rich: "rich", charts: "charts", canary: "canary", api: "api" };
const TITLES = { block: "Block", blocks: "Blocks", tx: "Transaction", txs: "Transactions", address: "Address", mempool: "Mempool", miners: "Miners", rich: "Rich list", charts: "Charts", canary: "Canary alarm", api: "API" };

function markTab(name) {
  for (const a of document.querySelectorAll(".tabs a")) a.classList.toggle("active", a.dataset.tab === name);
}

async function route() {
  clearTimeout(refreshTimer);
  resizeJobs = [];
  afterRender = [];
  const hash = location.hash.replace(/^#\/?/, "");
  const [path, query] = hash.split("?");
  const parts = path.split("/").map(decodeURIComponent);
  const params = new URLSearchParams(query || "");
  const offset = Math.max(0, parseInt(params.get("offset") || "0", 10) || 0);
  markTab(TAB_OF[parts[0]] ?? "");
  try {
    if (!parts[0]) await home();
    else if (parts[0] === "block" && parts[1]) await block(parts[1]);
    else if (parts[0] === "blocks") await blockList(parts[1] || undefined);
    else if (parts[0] === "tx" && parts[1]) await tx(parts[1]);
    else if (parts[0] === "txs") await txList(offset);
    else if (parts[0] === "address" && parts[1]) await address(parts[1], offset);
    else if (parts[0] === "mempool") await mempool();
    else if (parts[0] === "miners") await miners(params.get("window"));
    else if (parts[0] === "rich") await rich();
    else if (parts[0] === "charts") await charts(params.get("kind"));
    else if (parts[0] === "canary") await canary();
    else if (parts[0] === "api") apiPage();
    else throw new Error("unknown page");
    document.title = (TITLES[parts[0]] ? TITLES[parts[0]] + " · " : "") + "Canary Explorer";
  } catch (err) {
    fail(err);
  }
}

document.getElementById("search").addEventListener("submit", async (event) => {
  event.preventDefault();
  const input = document.getElementById("q");
  const q = input.value.trim();
  if (!q) return;
  try {
    const hit = await api("search?q=" + encodeURIComponent(q));
    input.value = "";
    if (hit.type === "block") location.hash = "#/block/" + hit.height;
    else if (hit.type === "tx") location.hash = "#/tx/" + hit.txid;
    else if (hit.type === "address") location.hash = "#/address/" + hit.address;
  } catch (err) {
    fail(err);
  }
});

window.addEventListener("hashchange", () => { window.scrollTo(0, 0); route(); });
api("labels").then((l) => { labels = l || {}; }).catch(() => {}).finally(route);
