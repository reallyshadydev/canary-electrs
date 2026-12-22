"use strict";
// Canary Explorer front end. Hash routes: #/, #/block/<h|hash>, #/tx/<id>,
// #/address/<addr>[?offset=n], #/mempool. All text is escaped before use.

const main = document.getElementById("main");
const FEATHERS = 100000000n;
let refreshTimer = null;

function esc(value) {
  return String(value ?? "").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));
}

function coin(feathers, sign) {
  if (feathers === null || feathers === undefined) return "—";
  let n = BigInt(feathers);
  const neg = n < 0n;
  if (neg) n = -n;
  const whole = n / FEATHERS;
  let frac = (n % FEATHERS).toString().padStart(8, "0").replace(/0+$/, "");
  const text = whole.toLocaleString("en-US") + (frac ? "." + frac : "");
  if (sign) return (neg ? "−" : "+") + text;
  return (neg ? "−" : "") + text;
}

function ms(t) {
  if (t === null || t === undefined) return null;
  return t > 1e12 ? t : t * 1000; // header time may be ms or s
}

function ago(t) {
  const m = ms(t);
  if (m === null) return "—";
  const s = Math.max(0, Math.round((Date.now() - m) / 1000));
  if (s < 60) return s + "s ago";
  if (s < 3600) return Math.floor(s / 60) + "m ago";
  if (s < 86400) return Math.floor(s / 3600) + "h " + Math.floor((s % 3600) / 60) + "m ago";
  return Math.floor(s / 86400) + "d ago";
}

function when(t) {
  const m = ms(t);
  if (m === null) return "—";
  return new Date(m).toLocaleString() + " (" + ago(t) + ")";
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
  addr: (a, label) => (a ? `<a class="mono" href="#/address/${encodeURIComponent(a)}" title="${esc(a)}">${esc(label ?? a)}</a>` : `<span class="muted">no address</span>`),
};

async function api(path) {
  const res = await fetch("api/" + path, { headers: { Accept: "application/json" } });
  let body = null;
  try { body = await res.json(); } catch (e) { /* not json */ }
  if (!res.ok) throw new Error((body && body.error) || "request failed (" + res.status + ")");
  return body;
}

function show(html) { main.innerHTML = html; }
function fail(err) { show(`<div class="err"><strong>Not found or unavailable.</strong><br><span class="muted">${esc(err.message)}</span></div>`); }

function outputLabel(o) {
  if (o.address) return link.addr(o.address, short(o.address, 14));
  const kind = (o.script && o.script.kind) || o.kind || "output";
  if (kind === "note" && o.script && o.script.text) return `<span class="pill">note</span> <span class="note">${esc(o.script.text)}</span>`;
  return `<span class="pill">${esc(kind)}</span>`;
}

// ---- pages ----

async function home() {
  const [tip, blocks, mem] = await Promise.all([api("tip"), api("blocks"), api("mempool")]);
  const rows = blocks.blocks.map((b) => `<tr>
      <td>${link.block(b.height, b.height.toLocaleString("en-US"))}</td>
      <td>${esc(ago(b.time))}</td>
      <td class="num">${b.tx_count}</td>
      <td class="num">${esc(bytes(b.size))}</td>
      <td class="num">${b.dimension}</td>
      <td>${b.miner ? link.addr(b.miner, short(b.miner, 9)) : '<span class="muted">—</span>'}</td>
      <td class="num">${esc(coin(b.reward))}</td></tr>`).join("");
  const oldest = blocks.blocks.length ? blocks.blocks[blocks.blocks.length - 1].height : 0;
  const memRows = mem.txs.slice(0, 8).map((t) => `<tr><td>${link.tx(t.txid)}</td><td class="num">${esc(coin(t.total_out))}</td><td class="num">${t.fee === null ? "—" : esc(coin(t.fee))}</td></tr>`).join("");
  show(`
    <div class="tiles">
      <div class="tile"><div class="k">Height</div><div class="v">${tip.height.toLocaleString("en-US")}</div></div>
      <div class="tile"><div class="k">Last block</div><div class="v">${esc(ago(tip.time))}</div></div>
      <div class="tile"><div class="k">Lattice dimension</div><div class="v">${tip.dimension}</div></div>
      <div class="tile"><div class="k">Mempool</div><div class="v"><a href="#/mempool">${mem.count} tx</a></div></div>
    </div>
    <div class="panel"><h2>Latest blocks</h2><div class="scroll"><table>
      <thead><tr><th>Height</th><th>Time</th><th class="num">Txs</th><th class="num">Size</th><th class="num">Dim</th><th>Paid to</th><th class="num">Reward</th></tr></thead>
      <tbody>${rows}</tbody></table></div>
      <div class="nav bottom">${oldest > 0 ? `<a class="btn ghost" href="#/blocks/${oldest - 1}">Older blocks</a>` : ""}</div>
    </div>
    <div class="panel"><h2>Unconfirmed transactions</h2>${mem.count ? `<div class="scroll"><table><thead><tr><th>Transaction</th><th class="num">Amount</th><th class="num">Fee</th></tr></thead><tbody>${memRows}</tbody></table></div>` : '<p class="muted">The mempool is empty.</p>'}</div>`);
  refreshTimer = setTimeout(route, 15000);
}

async function blockList(start) {
  const data = await api("blocks?start=" + encodeURIComponent(start));
  const rows = data.blocks.map((b) => `<tr><td>${link.block(b.height, b.height.toLocaleString("en-US"))}</td><td>${esc(when(b.time))}</td><td class="num">${b.tx_count}</td><td class="num">${esc(bytes(b.size))}</td><td>${b.miner ? link.addr(b.miner, short(b.miner, 9)) : "—"}</td><td class="num">${esc(coin(b.reward))}</td></tr>`).join("");
  const last = data.blocks.length ? data.blocks[data.blocks.length - 1].height : 0;
  const first = data.blocks.length ? data.blocks[0].height : 0;
  show(`<h1>Blocks ${last.toLocaleString("en-US")}–${first.toLocaleString("en-US")}</h1>
    <div class="nav">${first < data.tip ? `<a class="btn ghost" href="#/blocks/${Math.min(data.tip, first + 15)}">Newer</a>` : ""}${last > 0 ? `<a class="btn ghost" href="#/blocks/${last - 1}">Older</a>` : ""}</div>
    <div class="panel scroll"><table><thead><tr><th>Height</th><th>Time</th><th class="num">Txs</th><th class="num">Size</th><th>Paid to</th><th class="num">Reward</th></tr></thead><tbody>${rows}</tbody></table></div>`);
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
      <div class="k">Transactions</div><div class="v">${b.tx_count}</div>
      <div class="k">Size</div><div class="v">${esc(bytes(b.size))}</div>
      <div class="k">Reward</div><div class="v">${esc(coin(b.reward))} CANARY</div>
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
  show(`<h1>Address</h1><p class="sub">${esc(a.address)}</p>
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
  const rows = m.txs.map((t) => `<tr><td>${link.tx(t.txid)}</td><td class="num">${esc(bytes(t.size))}</td><td class="num">${esc(coin(t.total_out))}</td><td class="num">${t.fee === null ? "—" : esc(coin(t.fee))}</td></tr>`).join("");
  show(`<h1>Mempool</h1><p class="muted">${m.count} unconfirmed transaction(s), ${esc(bytes(m.bytes))}.</p>
    ${m.count ? `<div class="panel scroll"><table><thead><tr><th>Transaction</th><th class="num">Size</th><th class="num">Amount</th><th class="num">Fee</th></tr></thead><tbody>${rows}</tbody></table></div>` : ""}`);
}

async function route() {
  clearTimeout(refreshTimer);
  const hash = location.hash.replace(/^#\/?/, "");
  const [path, query] = hash.split("?");
  const parts = path.split("/").map(decodeURIComponent);
  const offset = Math.max(0, parseInt(new URLSearchParams(query || "").get("offset") || "0", 10) || 0);
  try {
    if (!parts[0]) await home();
    else if (parts[0] === "block" && parts[1]) await block(parts[1]);
    else if (parts[0] === "blocks" && parts[1]) await blockList(parts[1]);
    else if (parts[0] === "tx" && parts[1]) await tx(parts[1]);
    else if (parts[0] === "address" && parts[1]) await address(parts[1], offset);
    else if (parts[0] === "mempool") await mempool();
    else throw new Error("unknown page");
    document.title = (parts[0] ? parts[0][0].toUpperCase() + parts[0].slice(1) + " · " : "") + "Canary Explorer";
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
route();
