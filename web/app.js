"use strict";
// SDV browser front-end. The simulation itself runs in sdv_core.wasm (Rust).

const $ = (id) => document.getElementById(id);
const IDX = { t:0, x:1, y:2, yaw:3, v:4, yawRate:5, wheel:6, thr:7, brk:8, str:9, acc:10, dec:11, steerCmd:12, estop:13, state:14 };
const SAFETY = [
  { cls: "normal",   ico: "●", lbl: "NORMAL",   sub: "正常" },
  { cls: "degraded", ico: "▲", lbl: "DEGRADED", sub: "縮退運転" },
  { cls: "estop",    ico: "■", lbl: "E-STOP",   sub: "非常停止" },
];
const HISTORY_S = 10;
const SILENT0 = 15;            // 出力バッファ: SWCごとの無応答時間[ms] (engine, brake, steering, vehicledynamics)
let TIMEOUT_MS = 1000;         // ウォッチドッグのタイムアウト（Configの safety.heartbeat_timeout_ms に追従）
let vMax = 3.0, steerMax = 0.4; // グラフ・ハンドル表示のスケール（Configの車速上限・最大舵角に追従）
const FS0 = 19;                // 出力バッファ: ECU(engine, brake, steering)ごとのフェイルセーフ（bit0: 入力途絶, bit1: Safety途絶）
const stalled = [false, false, false, false];
let vcuStalled = false;
const bus = { delayTicks: 0, loss: 0, down: false };

let wasm, mem;
const trail = [];           // {x,y} (視点側の短い軌跡、最大6000点)
const path = [];            // 全体マップ用の間引き済み軌跡 {x,y}
let pathDist = 0;
const hist = [];            // {t,v,steer}
let paused = false, scenario = false, estop = false, speed = 1;
// ADR-0007: the requested gear (the simulator starts in D, as before the gear existed)
let gear = "D";
const GEAR_CODE = { N: 0, D: 1, R: 2 }, GEAR_NAME = ["N", "D", "R"];
let last = null, acc = 0;
const keys = new Set();
// キーのステアアシスト: 全舵を切るのに約0.8秒（実車のハンドルに近づける）、離すと約0.3秒でセンターへ
const KEY_STEER_RATE = 1.2, KEY_CENTER_RATE = 3.0, KEY_STEER_MIN_FRACTION = 0.1;
let centering = false;

function out() { return new Float32Array(mem.buffer, wasm.sdv_out_ptr(), wasm.sdv_out_len()); }

// 符号規約: モデル(C++/Rust)の steer は「正 = 左旋回(反時計回り)」。
// GUIのスライダー/キーは直感どおり「右 = 正」なので、モデルへ渡すときに符号を反転する。
function applyInput() {
  wasm.sdv_set_input(+$("thr").value, +$("brk").value, -Number($("str").value));
  wasm.sdv_set_gear(GEAR_CODE[gear]);
  wasm.sdv_set_estop(estop ? 1 : 0);
}

function setGear(next) {
  gear = next;
  for (const id of ["gearD", "gearN", "gearR"]) {
    const on = $(id).dataset.gear === gear;
    $(id).classList.toggle("on", on); $(id).setAttribute("aria-pressed", on);
  }
}
for (const id of ["gearD", "gearN", "gearR"]) $(id).addEventListener("click", () => setGear($(id).dataset.gear));

function resetSim() {
  wasm.sdv_reset();
  stalled.fill(false); vcuStalled = false;
  bus.delayTicks = 0; bus.loss = 0; bus.down = false;
  $("bdelay").value = 0; $("bloss").value = 0; syncBusUi();
  wasm.sdv_use_scenario(scenario ? 1 : 0);
  trail.length = 0; hist.length = 0; clearPath();
  applyInput();
  wasm.sdv_step(1);
}

// ECU構成図（Rust側の sdv_set_stall / sdv_set_vcu_stall / sdv_set_bus に対応）
// index: 0 engine, 1 brake, 2 steering, 3 plant(vehicledynamics)。VCUは別枠。
function makeNode(parent, name, sub, onClick) {
  const b = document.createElement("button");
  b.className = "swc"; b.setAttribute("aria-pressed", "false");
  b.innerHTML = `<span class="nm">${name}</span><span class="st">正常</span><span class="bar"><i></i></span>`;
  b.title = sub; b.addEventListener("click", onClick);
  parent.appendChild(b);
  return b;
}
const vcuEl = makeNode($("n_vcu"), "VCU（DriverInput · Safety）", "車両制御ユニット / ゲートウェイ", () => {
  vcuStalled = !vcuStalled; wasm.sdv_set_vcu_stall(vcuStalled ? 1 : 0);
});
const NODE_DEFS = [["Engine ECU", 0, "Engine"], ["Brake ECU", 1, "Brake"], ["Steering ECU", 2, "Steering"]];
const ecuEls = NODE_DEFS.map(([name, i, sub]) => makeNode($("ecus"), name, sub, () => {
  stalled[i] = !stalled[i]; wasm.sdv_set_stall(i, stalled[i] ? 1 : 0);
}));
const plantEl = makeNode($("n_plant"), "Plant（VehicleDynamics）", "制御対象。ECUではない", () => {
  stalled[3] = !stalled[3]; wasm.sdv_set_stall(3, stalled[3] ? 1 : 0);
});
function applyBus() { wasm.sdv_set_bus(bus.delayTicks, bus.loss * 10, bus.down ? 1 : 0); }
function syncBusUi() {
  $("bdelayO").value = bus.delayTicks * 10 + " ms"; $("blossO").value = bus.loss + " %";
  $("bdown").classList.toggle("on", bus.down); $("bdown").setAttribute("aria-pressed", bus.down);
  const bl = $("busline");
  bl.className = "busline" + (bus.down ? " down" : (bus.delayTicks || bus.loss) ? " degraded" : "");
  $("busLbl").textContent = bus.down ? "車載バス 断" : (bus.delayTicks || bus.loss)
    ? `車載バス 遅延 ${bus.delayTicks * 10} ms / 欠損 ${bus.loss} %` : "車載バス 正常";
}
$("bdelay").addEventListener("input", () => { bus.delayTicks = +$("bdelay").value; syncBusUi(); applyBus(); });
$("bloss").addEventListener("input", () => { bus.loss = +$("bloss").value; syncBusUi(); applyBus(); });
$("bdown").addEventListener("click", () => { bus.down = !bus.down; syncBusUi(); applyBus(); });

// 注入中の故障をRust側の状態から同期する（シナリオのイベントでも停止・バス断が起きるため）。
// ステップ実行後だけ同期する（クリック直後の古い値で上書きしないため）
function syncFaults(o) {
  for (let i = 0; i < 4; i++) stalled[i] = !!o[22 + i];
  vcuStalled = !!o[26];
  if (bus.down !== !!o[27]) { bus.down = !!o[27]; syncBusUi(); }
}

function setNode(b, { stalledNow, ms, text, warn }) {
  const dead = ms > TIMEOUT_MS;
  b.classList.toggle("stalled", stalledNow); b.classList.toggle("dead", dead || !!warn);
  b.setAttribute("aria-pressed", stalledNow);
  b.querySelector(".st").textContent = text;
  b.querySelector(".bar i").style.width = Math.min(100, (ms / TIMEOUT_MS) * 100) + "%";
}
function updateSwcs(o) {
  const sec = (ms) => (ms / 1000).toFixed(1);
  // ECU: ウォッチドッグ(VCU)の無応答判定 + ECU自身のフェイルセーフ
  ecuEls.forEach((b, k) => {
    const i = NODE_DEFS[k][1], ms = o[SILENT0 + i], fs = o[FS0 + k] | 0;
    let text = ms > TIMEOUT_MS ? `応答なし ${sec(ms)}s` : stalled[i] ? `停止中 ${sec(ms)}s` : "正常";
    if (fs & 2) text += "\n⚠ 自律EStop"; else if (fs & 1) text += "\n⚠ 入力0扱い";
    setNode(b, { stalledNow: stalled[i], ms, text, warn: fs });
  });
  const pms = o[SILENT0 + 3];
  setNode(plantEl, { stalledNow: stalled[3], ms: pms,
    text: pms > TIMEOUT_MS ? `応答なし ${sec(pms)}s` : stalled[3] ? `停止中 ${sec(pms)}s` : "正常" });
  setNode(vcuEl, { stalledNow: vcuStalled, ms: 0, text: vcuStalled ? "停止中（Safety/入力を送信しない）" : "正常",
    warn: vcuStalled && (o[FS0] | 0) & 2 });
}

function clearPath() { path.length = 0; pathDist = 0; trail.length = 0; }
$("clearTrail").addEventListener("click", clearPath);
// 5cm以上動いたときだけ点を追加（長時間でも点数が増えすぎない）
function addPath(x, y) {
  const p = path[path.length - 1];
  if (p) { const d = Math.hypot(x - p.x, y - p.y); if (d < 0.05) return; pathDist += d; }
  path.push({ x, y });
}

function setSlider(id, v) { $(id).value = v; $(id + "O").value = (+v).toFixed(2); }
for (const id of ["thr", "brk", "str"]) $(id).addEventListener("input", () => { $(id + "O").value = (+$(id).value).toFixed(2); if (id === "str") centering = false; });
$("spd").addEventListener("input", () => { speed = +$("spd").value; $("spdO").value = speed.toFixed(1) + "x"; });

function setEstop(on) {
  if (wasm) wasm.sdv_set_estop(on ? 1 : 0);
  estop = on;
  $("estop").classList.toggle("on", on); $("estop").setAttribute("aria-pressed", on);
  $("estop").textContent = on ? "E-STOP 作動中（再押下で解除）" : "E-STOP（Space）";
}
$("estop").addEventListener("click", () => setEstop(!estop));
$("scn").addEventListener("click", () => {
  setScenarioMode(!scenario);
  resetSim();
});
$("reset").addEventListener("click", () => { setEstop(false); resetSim(); });
$("pause").addEventListener("click", () => { paused = !paused; $("pause").classList.toggle("on", paused); $("pause").textContent = paused ? "再開" : "一時停止"; });

addEventListener("keydown", (e) => {
  if (e.code === "Space") { e.preventDefault(); if (!e.repeat) setEstop(!estop); return; }
  keys.add(e.code);
  if (e.code.startsWith("Arrow")) e.preventDefault();
});
addEventListener("keyup", (e) => {
  keys.delete(e.code);
  if (["ArrowLeft", "ArrowRight", "KeyA", "KeyD"].includes(e.code)) centering = true;
});

function keyboardControl(dt) {
  if (scenario) return;
  let thr = +$("thr").value, brk = +$("brk").value, str = +$("str").value;
  const up = keys.has("ArrowUp") || keys.has("KeyW"), down = keys.has("ArrowDown") || keys.has("KeyS");
  const left = keys.has("ArrowLeft") || keys.has("KeyA"), right = keys.has("ArrowRight") || keys.has("KeyD");
  thr = Math.min(1, Math.max(0, thr + (up ? 1.5 : -2.5) * dt));
  brk = Math.min(1, Math.max(0, brk + (down ? 2.5 : -3.5) * dt));
  if (!$("assist").checked) {
    if (left || right) str = Math.min(1, Math.max(-1, str + (right ? 1 : -1) * 2.5 * dt));
    else if (up || down) str *= Math.max(0, 1 - 4 * dt); // self-centre while driving
  } else {
    // アシスト: 実車のハンドルのように、ゆっくり切り、離すと戻り、速いほど切れる範囲を絞る
    if (left || right) { str += (right ? 1 : -1) * KEY_STEER_RATE * dt; centering = false; }
    else if (centering) { const d = KEY_CENTER_RATE * dt; str = Math.abs(str) <= d ? 0 : str - Math.sign(str) * d; }
    // 上限は Rust 側(Config)の「その速度で有効な舵角」から。タイヤの限界を超える入力を無駄に切らせない
    const cap = Math.min(1, Math.max(KEY_STEER_MIN_FRACTION, wasm.sdv_max_steer_at_speed(out()[IDX.v]) / steerMax));
    str = Math.min(cap, Math.max(-cap, str));
  }
  // Keys only take over the sliders while a key is held; otherwise manual slider values stay.
  if (keys.size) { setSlider("thr", thr); setSlider("brk", brk); setSlider("str", str); }
  else if (centering) { setSlider("str", str); if (str === 0) centering = false; } // 矢印キーを離したあと、ハンドルだけ戻す
}

// ---------- rendering ----------
const css = (n) => getComputedStyle(document.documentElement).getPropertyValue(n).trim();
function fit(c) {
  const r = c.getBoundingClientRect(), d = devicePixelRatio || 1;
  const w = Math.round(r.width * d), h = Math.round(r.height * d);
  if (c.width !== w || c.height !== h) { c.width = w; c.height = h; }
  return d;
}

function drawView(o) {
  const c = $("view"), d = fit(c), g = c.getContext("2d");
  const W = c.width, H = c.height, S = 220 * d; // px per metre
  g.fillStyle = css("--bg"); g.fillRect(0, 0, W, H);
  const cx = W / 2, cy = H / 2;
  const sx = (x) => cx + (x - o[IDX.x]) * S, sy = (y) => cy - (y - o[IDX.y]) * S;

  // grid (0.25 m) follows the world so motion is visible
  g.strokeStyle = css("--grid"); g.lineWidth = d; g.beginPath();
  const step = 0.25, x0 = Math.floor((o[IDX.x] - cx / S) / step) * step, y0 = Math.floor((o[IDX.y] - cy / S) / step) * step;
  for (let x = x0; sx(x) < W + 1; x += step) { g.moveTo(sx(x), 0); g.lineTo(sx(x), H); }
  for (let y = y0; sy(y) > -1; y += step) { g.moveTo(0, sy(y)); g.lineTo(W, sy(y)); }
  g.stroke();

  // origin
  g.fillStyle = css("--sub"); g.beginPath(); g.arc(sx(0), sy(0), 4 * d, 0, 7); g.fill();

  // trail
  g.strokeStyle = css("--trail"); g.lineWidth = 3 * d; g.lineJoin = "round"; g.beginPath();
  trail.forEach((p, i) => (i ? g.lineTo(sx(p.x), sy(p.y)) : g.moveTo(sx(p.x), sy(p.y))));
  g.stroke();

  // car (bicycle model: 0.20 m wheelbase)
  const L = 0.20 * S, Wd = 0.12 * S, yaw = o[IDX.yaw], steer = o[IDX.steerCmd];
  g.save(); g.translate(cx, cy); g.rotate(-yaw);
  g.fillStyle = estop || o[IDX.state] === 2 ? css("--danger") : css("--car");
  g.beginPath(); g.roundRect(-L * 0.25, -Wd / 2, L * 1.5, Wd, 6 * d); g.fill();
  // wheels: rear fixed, front steered
  g.fillStyle = "#111";
  for (const [wx, ang] of [[0, 0], [L, -steer]]) for (const wy of [-Wd / 2, Wd / 2]) {
    g.save(); g.translate(wx, wy); g.rotate(ang);
    g.fillRect(-L * 0.12, -2 * d, L * 0.24, 4 * d); g.restore();
  }
  g.fillStyle = "#fff"; g.beginPath(); g.moveTo(L * 1.25, 0); g.lineTo(L * 0.95, -Wd * 0.22); g.lineTo(L * 0.95, Wd * 0.22); g.fill();
  g.restore();

  g.fillStyle = css("--sub"); g.font = `${11 * d}px system-ui`;
  g.fillText("グリッド 0.25 m", 8 * d, H - 8 * d);
}

// ステアリングホイール: 舵角(steerCmd, 最大±0.4rad)を ±450° の見た目回転に対応させる（表示用の比率）
function drawWheel(o) {
  const c = $("wheel"), d = fit(c), g = c.getContext("2d");
  const W = c.width, H = c.height, r = Math.min(W, H) * 0.38;
  // steerCmd > 0 は左旋回 → ハンドルは反時計回り（canvasのrotateは時計回りが正なので符号反転）。表示角は右回り=+
  const steer = o[IDX.steerCmd], rot = -(steer / steerMax) * (450 * Math.PI / 180);
  g.clearRect(0, 0, W, H);
  g.save(); g.translate(W / 2, H / 2 - 6 * d); g.rotate(rot);
  g.strokeStyle = css("--ink"); g.fillStyle = css("--ink"); g.lineCap = "round";
  g.lineWidth = r * 0.16; g.beginPath(); g.arc(0, 0, r, 0, 7); g.stroke();       // リム
  g.lineWidth = r * 0.12; g.beginPath(); g.moveTo(-r, 0); g.lineTo(r, 0);        // 左右スポーク
  g.moveTo(0, 0); g.lineTo(0, r); g.stroke();                                    // 下スポーク
  g.beginPath(); g.arc(0, 0, r * 0.2, 0, 7); g.fill();                           // ハブ
  g.fillStyle = css("--accent"); g.beginPath(); g.roundRect(-r * 0.06, -r - r * 0.12, r * 0.12, r * 0.24, 3 * d); g.fill(); // 12時マーク
  g.restore();
  g.fillStyle = css("--sub"); g.font = `${11 * d}px system-ui`; g.textAlign = "center";
  g.fillText(`${(rot * 180 / Math.PI).toFixed(0)}°`, W / 2, H - 4 * d); g.textAlign = "start";
}

// 軌跡全体を枠に収めて描く（全体を自動フィット、等縮尺）。現在位置は丸で表示
function drawMap(o) {
  const c = $("map"), d = fit(c), g = c.getContext("2d");
  const W = c.width, H = c.height, pad = 16 * d;
  g.fillStyle = css("--bg"); g.fillRect(0, 0, W, H);
  g.strokeStyle = css("--line"); g.lineWidth = d; g.strokeRect(0.5, 0.5, W - 1, H - 1);
  const cur = { x: o[IDX.x], y: o[IDX.y] }, pts = path.concat([cur, { x: 0, y: 0 }]);
  let x0 = Infinity, x1 = -Infinity, y0 = Infinity, y1 = -Infinity;
  for (const p of pts) { x0 = Math.min(x0, p.x); x1 = Math.max(x1, p.x); y0 = Math.min(y0, p.y); y1 = Math.max(y1, p.y); }
  const span = Math.max(x1 - x0, y1 - y0, 0.5); // 最小0.5m幅
  const S = Math.min((W - 2 * pad) / span, (H - 2 * pad) / span);
  const ox = W / 2 - ((x0 + x1) / 2) * S, oy = H / 2 + ((y0 + y1) / 2) * S;
  const X = (x) => ox + x * S, Y = (y) => oy - y * S;
  g.fillStyle = css("--sub"); g.beginPath(); g.arc(X(0), Y(0), 4 * d, 0, 7); g.fill(); // スタート地点
  g.strokeStyle = css("--accent"); g.lineWidth = 2.5 * d; g.lineJoin = "round"; g.beginPath();
  path.forEach((p, i) => (i ? g.lineTo(X(p.x), Y(p.y)) : g.moveTo(X(p.x), Y(p.y))));
  g.lineTo(X(cur.x), Y(cur.y)); g.stroke();
  g.fillStyle = estop || o[IDX.state] === 2 ? css("--danger") : css("--car");
  g.beginPath(); g.arc(X(cur.x), Y(cur.y), 5 * d, 0, 7); g.fill();
  g.fillStyle = css("--sub"); g.font = `${11 * d}px system-ui`;
  g.fillText(`表示幅 ${span.toFixed(1)} m`, 8 * d, H - 8 * d);
  $("dist").textContent = pathDist.toFixed(2) + " m";
}

function drawChart() {
  const c = $("chart"), d = fit(c), g = c.getContext("2d");
  const W = c.width, H = c.height;
  g.clearRect(0, 0, W, H);
  g.strokeStyle = css("--line"); g.lineWidth = d; g.strokeRect(0.5, 0.5, W - 1, H - 1);
  if (hist.length < 2) return;
  const t1 = hist[hist.length - 1].t, t0 = Math.max(0, t1 - HISTORY_S);
  const X = (t) => ((t - t0) / HISTORY_S) * W;
  const line = (key, color, lo, hi) => {
    g.strokeStyle = color; g.lineWidth = 2 * d; g.beginPath();
    hist.forEach((p, i) => { const y = H - ((p[key] - lo) / (hi - lo)) * (H - 8 * d) - 4 * d; i ? g.lineTo(X(p.t), y) : g.moveTo(X(p.t), y); });
    g.stroke();
  };
  line("v", css("--accent"), 0, vMax * 1.07);
  line("steer", css("--ok"), -steerMax * 1.12, steerMax * 1.12);
  g.font = `${11 * d}px system-ui`;
  g.fillStyle = css("--accent"); g.fillText(`v (0–${vMax} m/s)`, 8 * d, 14 * d);
  g.fillStyle = css("--ok"); g.fillText(`steer cmd (±${steerMax} rad, +=左)`, 110 * d, 14 * d);
}

function updateHud(o) {
  const deg = (r) => (r * 180 / Math.PI).toFixed(1);
  $("s_t").textContent = o[IDX.t].toFixed(2);
  $("s_v").textContent = o[IDX.v].toFixed(2);
  $("s_x").textContent = o[IDX.x].toFixed(2);
  $("s_y").textContent = o[IDX.y].toFixed(2);
  $("s_yaw").textContent = deg(o[IDX.yaw]);
  $("s_yr").textContent = deg(o[IDX.yawRate]);
  $("s_w").textContent = o[IDX.wheel].toFixed(1);
  $("s_sc").textContent = deg(o[IDX.steerCmd]);
  $("s_ac").textContent = o[IDX.acc].toFixed(2);
  $("s_dc").textContent = o[IDX.dec].toFixed(2);
  const sf = SAFETY[o[IDX.state]] || { cls: "degraded", ico: "?", lbl: "UNKNOWN", sub: "不明" };
  $("safety").className = "safety " + sf.cls;
  // 手動E-STOPでもウォッチドッグ由来のEStopでも、走行ビューに赤枠とバナーを出す
  const sysEstop = o[IDX.state] === 2;
  $("viewwrap").classList.toggle("estop", sysEstop || estop);
  $("estopBanner").textContent = estop ? "■ E-STOP 作動中" : "■ E-STOP（ウォッチドッグ検出）";
  $("safetyIco").textContent = sf.ico; $("safetyLbl").textContent = sf.lbl; $("safetySub").textContent = sf.sub;
  // The engaged gear; while D <-> R waits for a standstill it differs from the selected one
  const engaged = GEAR_NAME[wasm.sdv_gear()] ?? "?";
  $("gearO").value = scenario || engaged === gear ? engaged : `${engaged}（${gear} は停止後）`;
  if (scenario) { setSlider("thr", o[IDX.thr]); setSlider("brk", o[IDX.brk]); setSlider("str", -o[IDX.str]); }
}

// ---------- デジタルツイン（twin.js）から使う口 ----------
// twin.js は、この画面のシミュレーションと同じ入力を Pi に送り、両方の状態を比べる（ADR-0006）。
let twinStep = null;            // シミュレーションを 1 周期（10 ms）進めるたびに呼ぶ
const TWIN_LOCKED = ["spd", "pause", "scn", "reset", "scnPlay"];
window.sdvSim = {
  ready: () => !!wasm,
  /** 1 周期ごとに fn(状態) を呼ぶ。null で止める */
  onStep(fn) { twinStep = fn; },
  state(o = out()) { return { t: o[IDX.t], x: o[IDX.x], y: o[IDX.y], yaw: o[IDX.yaw], v: o[IDX.v] }; },
  /** いまシミュレーションに与えている入力（モデルの符号: steer は左が +） */
  input() { return { throttle: +$("thr").value, brake: +$("brk").value, steer: -Number($("str").value), estop, gear }; },
  /** Pi と同じ初期状態から始める: シナリオを止め、等速・再生中にして、リセットする */
  startTwin() {
    if (scenario) setScenarioMode(false);
    if (paused) $("pause").click();
    speed = 1; $("spd").value = 1; $("spdO").value = "1.0x";
    setEstop(false);
    resetSim();
  },
  /** 操作中は、時間の進み方やシナリオを変える操作を止める（ずれの比較が意味をなくすため） */
  lock(on) { for (const id of TWIN_LOCKED) { const b = $(id); if (b) b.disabled = on; } },
  /** 設定が既定値か（Pi のシミュレーションは既定の設定で動く） */
  usesDefaultConfig() {
    wasm.sdv_config_json(); const now = bufText();
    wasm.sdv_default_config_json(); const def = bufText();
    return JSON.stringify(JSON.parse(now)) === JSON.stringify(JSON.parse(def));
  },
};

function frame(ts) {
  requestAnimationFrame(frame);
  const dt = last == null ? 0 : Math.min(0.1, (ts - last) / 1000);
  last = ts;
  if (!paused) {
    keyboardControl(dt);
    if (!scenario) applyInput(); // シナリオ中は入力もE-Stopもシナリオ（イベント）が決める。E-STOPボタンは押したときだけ反映
    acc += dt * speed;
    let n = Math.min(Math.floor(acc / 0.01), 50);
    acc -= n * 0.01;
    const stepped = n > 0;
    while (n-- > 0) {
      wasm.sdv_step(1);
      const o = out();
      trail.push({ x: o[IDX.x], y: o[IDX.y] }); addPath(o[IDX.x], o[IDX.y]);
      hist.push({ t: o[IDX.t], v: o[IDX.v], steer: o[IDX.steerCmd] });
      if (twinStep) twinStep(o);
    }
    if (stepped) syncFaults(out());
    if (trail.length > 6000) trail.splice(0, trail.length - 6000);
    while (hist.length && hist[0].t < hist[hist.length - 1].t - HISTORY_S - 1) hist.shift();
  }
  const o = out();
  drawView(o); drawWheel(o); drawChart(); drawMap(o); updateHud(o); updateSwcs(o); pollTrial(o);
}

// ---------- Config / NVM（Rust側の sdv_nvm_* / sdv_boot に対応）----------
const PRESETS = {
  sport: { vehicle_spec: { max_accel_mps2: 4.0, top_speed_mps: 5.0 } },
  strict: { tuning: { safety: { heartbeat_timeout_ms: 300 }, failsafe: { safety_timeout_ms: 50, driver_timeout_ms: 100 } } },
  bad: { vehicle_spec: { max_accel_mps2: 99, max_steer_angle_rad: 1.2 }, tuning: { safety: { heartbeat_timeout_ms: 50 } } },
};
// 路面のおおよその摩擦係数 mu（ゴムタイヤ。目安であり、実測で置き換える）
const SURFACES = [["フローリング", 0.6], ["カーペット", 0.8], ["アスファルト(乾)", 0.9], ["濡れた路面", 0.4], ["氷", 0.1]];
// 編集フォームの項目: [グループ, 見出し, [[JSONのパス, ラベル, 単位, 刻み]...]]
const FIELDS = [
  ["vehicle_spec", "車体の諸元（データシート・実測）", [
    ["wheelbase_m", "ホイールベース", "m", 0.01], ["wheel_radius_m", "タイヤ半径", "m", 0.005],
    ["max_steer_angle_rad", "最大舵角", "rad", 0.01], ["steer_time_constant_s", "操舵の遅れ(時定数)", "s", 0.01],
    ["top_speed_mps", "最高速度", "m/s", 0.1], ["max_accel_mps2", "最大加速", "m/s²", 0.1],
    ["max_decel_mps2", "最大減速", "m/s²", 0.1], ["estop_decel_mps2", "非常停止の減速能力", "m/s²", 0.1]]],
  ["physics", "物理（世界の値）", [
    ["gravity_mps2", "重力加速度", "m/s²", 0.01], ["tire_friction_mu", "タイヤの摩擦係数 μ", "", 0.05], ["drag_coeff", "走行抵抗", "1/s", 0.01]]],
  ["tuning", "調整（ソフトの設定）", [
    ["estop_max_decel_mps2", "E-Stop時の減速指令", "m/s²", 0.1],
    ["safety.heartbeat_timeout_ms", "ウォッチドッグ時間", "ms", 50],
    ["failsafe.driver_timeout_ms", "ECUの運転入力途絶", "ms", 10],
    ["failsafe.safety_timeout_ms", "ECUのSafety途絶", "ms", 10]]],
];
const SRC_NAMES = ["Active（現行の設定）", "Backup（Activeが壊れていたため）", "既定値（NVMが空か両方破損）"];
let bootSource = 2;

function putText(str) {
  const bytes = new TextEncoder().encode(str);
  const p = wasm.sdv_alloc(bytes.length);
  new Uint8Array(mem.buffer, p, bytes.length).set(bytes);
  return [p, bytes.length];
}
function readBuf() { return new Uint8Array(mem.buffer, wasm.sdv_buf_ptr(), wasm.sdv_buf_len()).slice(); }
function bufText() { return new TextDecoder().decode(readBuf()); }

// ブラウザのlocalStorageを疑似NVMの記憶媒体にする（使えない環境ではメモリ上のみ）
const LS_KEY = (slot) => "sdv.nvm." + slot;
function persistNvm() {
  try {
    for (const slot of [0, 1]) {
      if (wasm.sdv_nvm_read(slot)) localStorage.setItem(LS_KEY(slot), btoa(String.fromCharCode(...readBuf())));
      else localStorage.removeItem(LS_KEY(slot));
    }
  } catch (_) { /* localStorage unavailable */ }
}
function restoreNvm() {
  try {
    for (const slot of [0, 1]) {
      const b64 = localStorage.getItem(LS_KEY(slot));
      if (!b64) continue;
      const bytes = Uint8Array.from(atob(b64), (c) => c.charCodeAt(0));
      const p = wasm.sdv_alloc(bytes.length);
      new Uint8Array(mem.buffer, p, bytes.length).set(bytes);
      wasm.sdv_nvm_write(slot, p, bytes.length); wasm.sdv_free(p, bytes.length);
    }
  } catch (_) { /* ignore */ }
}

function showMsg(text, ok) { const m = $("cfgMsg"); m.textContent = text; m.className = "msg " + (ok ? "ok" : "err"); }
function slotText(name, st) { return `${name}: ` + (st === -1 ? "空" : st === -2 ? "破損" : `正常 (seq ${st})`); }
function refreshNvm() {
  const box = $("nvmStatus"); box.textContent = "";
  for (const [name, slot] of [["Active", 0], ["Backup", 1]]) {
    const st = wasm.sdv_nvm_slot_status(slot), sp = document.createElement("span");
    sp.textContent = slotText(name, st); if (st === -2) sp.className = "bad"; box.appendChild(sp);
  }
  const src = document.createElement("span"); src.className = "src"; src.textContent = "起動時の読み込み元: " + SRC_NAMES[bootSource]; box.appendChild(src);
}
// 実行中のConfigをUI（フォーム・テキスト・グラフのスケール・ウォッチドッグの表示）へ反映
function applyConfigToUi() {
  wasm.sdv_config_json();
  const text = bufText(), cfg = JSON.parse(text);
  $("cfgText").value = text;
  TIMEOUT_MS = cfg.tuning.safety.heartbeat_timeout_ms;
  vMax = +cfg.vehicle_spec.top_speed_mps.toFixed(1); steerMax = +cfg.vehicle_spec.max_steer_angle_rad.toFixed(2);
  syncFormFromText();
}
function bootFromNvm() {
  bootSource = wasm.sdv_boot();
  applyConfigToUi(); setEstop(false); resetSim(); refreshNvm(); refreshLog();
}

// ---------- 試験適用（Config を保存したあと一定時間だけ様子を見て、異常なら自動で元に戻す: ADR-0003 §5）----------
// 出力バッファの末尾: [28] 状態(0なし 1試験中 2合格 3不合格) [29] 残りms [30] 理由(1 Degraded, 2 E-STOP) [31] Configの世代
const TRIAL = { STATE: 28, REMAINING: 29, REASON: 30 };
const TRIAL_REASONS = { 1: "Degraded（縮退）", 2: "E-STOP" };
let lastTrialState = 0;

function pollTrial(o) {
  const state = o[TRIAL.STATE], box = $("trialStatus");
  if (state === 1) {
    box.className = "trialstatus running";
    box.textContent = `試験適用中: 残り ${(o[TRIAL.REMAINING] / 1000).toFixed(1)} 秒（異常があれば自動で元に戻します）`;
  } else if (state === 2) {
    box.className = "trialstatus passed"; box.textContent = "試験適用: 合格。この設定が有効です。";
  } else if (state === 3) {
    box.className = "trialstatus failed";
    box.textContent = `試験適用: 不合格（${TRIAL_REASONS[o[TRIAL.REASON]] || "異常"}）→ 自動で元の設定に戻しました。`;
  } else { box.className = "trialstatus"; box.textContent = ""; }
  if (state === lastTrialState) return;
  lastTrialState = state;
  refreshLog();
  if (state === 3) {
    // コアがNVMを元に戻して再起動した。ブラウザ側の保存・表示・故障注入の表示を追従させる
    persistNvm();
    // コアが再起動した。起動元は、NVMに有効な記録が残っていればそれ、なければ既定値
    bootSource = wasm.sdv_nvm_slot_status(0) >= 0 ? 0 : wasm.sdv_nvm_slot_status(1) >= 0 ? 1 : 2;
    applyConfigToUi(); setEstop(false); resetSim(); refreshNvm();
    showMsg(`試験適用に失敗（${TRIAL_REASONS[o[TRIAL.REASON]] || "異常"}）したので、自動で元の設定に戻しました。`, false);
  } else if (state === 2) {
    showMsg("試験適用に合格しました。この設定が有効です。", true);
  }
}

function refreshLog() {
  wasm.sdv_config_log_json();
  let entries = [];
  try { entries = JSON.parse(bufText()); } catch (_) { /* ignore */ }
  const DETAIL = {
    trial_failed: { estop: "E-STOP", degraded: "Degraded" },
    boot: { active: "Active から", backup: "Backup から", defaults: "既定値で" },
    rolled_back: { "factory defaults": "既定値へ", "previous config": "ひとつ前の設定へ" },
  };
  const detail = (e) => (e.event === "trial_started" ? e.detail.replace(" ms", "ミリ秒") : (DETAIL[e.event] || {})[e.detail] || "");
  const NAMES = { boot: "起動", commit: "保存", rollback: "手動で戻す", trial_started: "試験適用 開始", trial_passed: "試験適用 合格", trial_failed: "試験適用 不合格", rolled_back: "自動で戻した", trial_cancelled: "試験適用 中止" };
  $("cfgLog").textContent = entries.slice(-30).map((e) =>
    `起動#${e.boot} t=${e.t_s.toFixed(2)}s  世代${e.seq}  ${NAMES[e.event] || e.event}${detail(e) ? "（" + detail(e) + "）" : ""}`).join("\n") || "（まだありません）";
}

$("cfgSave").addEventListener("click", () => {
  const [p, n] = putText($("cfgText").value);
  const r = wasm.sdv_nvm_commit(p, n); wasm.sdv_free(p, n);
  if (r === 0) {
    persistNvm(); bootFromNvm();
    const sec = parseFloat($("trialSec").value);
    if ($("trialOn").checked && sec >= 0.1 && sec <= 60 && wasm.sdv_trial_start(Math.round(sec * 1000)) === 0) {
      showMsg(`検証に通ったので保存し、再起動して適用しました。これから ${sec} 秒の試験適用です。`, true);
    } else {
      showMsg("検証に通ったので保存し、再起動して適用しました（試験適用なし）。", true);
    }
    refreshLog();
  }
  else if (r === 1) showMsg("拒否しました（何も保存していません）:\n" + bufText(), false);
  else showMsg("文字コードが不正です。", false);
});
$("cfgRollback").addEventListener("click", () => {
  if (wasm.sdv_nvm_rollback() === 0) { persistNvm(); bootFromNvm(); showMsg("ひとつ前のConfigに戻して再起動しました。", true); }
  else showMsg("戻せるバックアップがありません。", false);
});
$("nvmReboot").addEventListener("click", () => { bootFromNvm(); showMsg("NVMから読み込んで再起動しました。", true); });
for (const [id, slot, name] of [["corruptA", 0, "Active"], ["corruptB", 1, "Backup"]]) {
  $(id).addEventListener("click", () => {
    wasm.sdv_nvm_corrupt(slot); persistNvm(); refreshNvm();
    showMsg(`${name}を破損させました（データがあれば1バイト反転）。「再起動」で復旧動作を確認できます。`, true);
  });
}
$("nvmWipe").addEventListener("click", () => {
  wasm.sdv_nvm_erase(0); wasm.sdv_nvm_erase(1); persistNvm(); refreshNvm();
  showMsg("NVMを消去しました。次の再起動は既定値で起動します。", true);
});
for (const b of document.querySelectorAll(".preset")) {
  b.addEventListener("click", () => {
    const k = b.dataset.p;
    if (k === "default") { wasm.sdv_default_config_json(); $("cfgText").value = bufText(); }
    else $("cfgText").value = JSON.stringify(PRESETS[k], null, 2);
    syncFormFromText();
    showMsg("テキストを入れ替えました。「検証して保存」で反映します。", true);
  });
}

// ---------- 編集フォーム（諸元 / 物理 / 調整）と導出値 ----------
// 正本は cfgText のJSON。フォームはその別表示で、入力するとJSONへ書き戻す。導出値は編集中のJSONをWASMに渡して計算する（JSに式を持たない）。
const getPath = (o, path) => path.split(".").reduce((a, k) => (a == null ? undefined : a[k]), o);
function setPath(o, path, v) {
  const ks = path.split("."); let a = o;
  for (const k of ks.slice(0, -1)) { if (typeof a[k] !== "object" || a[k] === null) a[k] = {}; a = a[k]; }
  a[ks[ks.length - 1]] = v;
}
function defaultConfig() { wasm.sdv_default_config_json(); return JSON.parse(bufText()); }
function mergeInto(base, part) {
  for (const [k, v] of Object.entries(part)) {
    if (v && typeof v === "object" && !Array.isArray(v) && base[k] && typeof base[k] === "object") mergeInto(base[k], v);
    else base[k] = v;
  }
  return base;
}
// テキストが新形式(schema 2)として読めるなら、不足項目を既定値で埋めた設定を返す。旧形式・壊れたJSONは null
function draftFromText() {
  let o; try { o = JSON.parse($("cfgText").value); } catch (_) { return null; }
  if (!o || typeof o !== "object" || o.schema === 1 || ["engine", "brake", "steering", "vehicle", "safety", "failsafe"].some((k) => k in o)) return null;
  return mergeInto(defaultConfig(), o);
}
function buildForm() {
  const box = $("cfgForm"); box.textContent = "";
  for (const [group, title, items] of FIELDS) {
    const fs = document.createElement("fieldset"), lg = document.createElement("legend"), grid = document.createElement("div");
    lg.textContent = title; grid.className = "grid"; fs.append(lg, grid);
    for (const [path, label, unit, step] of items) {
      const id = `f_${group}_${path.replace(/\./g, "_")}`, l = document.createElement("label"), inp = document.createElement("input");
      l.htmlFor = id; l.textContent = label + (unit ? ` [${unit}]` : "");
      Object.assign(inp, { id, type: "number", step }); inp.dataset.path = `${group}.${path}`;
      inp.addEventListener("input", onFormInput);
      grid.append(l, inp);
    }
    if (group === "physics") {
      const row = document.createElement("div"); row.className = "btns"; row.style.gridColumn = "1/-1";
      const t = document.createElement("small"); t.textContent = "路面の目安:"; row.append(t);
      for (const [name, mu] of SURFACES) {
        const b = document.createElement("button"); b.textContent = `${name} ${mu}`;
        b.addEventListener("click", () => { setFormValue("physics.tire_friction_mu", mu); onFormInput(); });
        row.append(b);
      }
      grid.append(row);
    }
    box.append(fs);
  }
}
function setFormValue(path, v) { const el = box_(path); if (el) el.value = v; }
function box_(path) { return $("cfgForm").querySelector(`input[data-path="${path}"]`); }
function syncFormFromText() {
  const d = draftFromText(), form = $("cfgForm");
  form.style.display = d ? "" : "none";
  if (d) for (const el of form.querySelectorAll("input")) el.value = +getPath(d, el.dataset.path).toPrecision(7);
  refreshDerived();
}
function onFormInput() {
  const d = draftFromText() || defaultConfig();
  for (const el of $("cfgForm").querySelectorAll("input")) {
    if (el.value !== "" && el.checkValidity()) setPath(d, el.dataset.path, parseFloat(el.value));
  }
  $("cfgText").value = JSON.stringify(d, null, 2);
  refreshDerived();
}
$("cfgText").addEventListener("input", syncFormFromText);

function refreshDerived() {
  const [p, n] = putText($("cfgText").value);
  const r = wasm.sdv_derived_json_for(p, n); wasm.sdv_free(p, n);
  const msg = $("derivedMsg"), list = $("derivedList");
  if (r !== 0) {
    list.textContent = ""; derivedCurve = null; drawTurnChart();
    msg.textContent = r === 1 ? "範囲外・不正な項目があります（保存は拒否されます）:\n" + bufText() : "文字コードが不正です。";
    msg.className = "msg err"; return;
  }
  msg.textContent = ""; msg.className = "msg";
  const rep = JSON.parse(bufText()), dv = rep.derived;
  const rows = [
    ["最小旋回半径（フルロック）", dv.min_turn_radius_m.toFixed(2) + " m"],
    ["横加速度の上限 μ·g", dv.max_lateral_accel_mps2.toFixed(2) + " m/s²"],
    ["臨界速度（これ以上は舵角が制限される）", dv.critical_speed_mps.toFixed(2) + " m/s"],
  ];
  list.textContent = "";
  for (const [k, v] of rows) { const dt = document.createElement("dt"), dd = document.createElement("dd"); dt.textContent = k; dd.textContent = v; list.append(dt, dd); }
  derivedCurve = rep; drawTurnChart();
}
let derivedCurve = null;
function drawTurnChart() {
  const c = $("turnChart"), d = fit(c), g = c.getContext("2d"), W = c.width, H = c.height;
  g.clearRect(0, 0, W, H); g.strokeStyle = css("--line"); g.lineWidth = d; g.strokeRect(0.5, 0.5, W - 1, H - 1);
  if (!derivedCurve) return;
  const pts = derivedCurve.turn_curve, vTop = pts[pts.length - 1].speed_mps;
  const rMax = Math.max(...pts.map((p) => p.turn_radius_m)) * 1.1, pad = 6 * d;
  const X = (v) => pad + (v / vTop) * (W - 2 * pad), Y = (r) => H - pad - (r / rMax) * (H - 2 * pad - 12 * d);
  const vc = derivedCurve.derived.critical_speed_mps;
  if (vc < vTop) { g.setLineDash([4 * d, 3 * d]); g.strokeStyle = css("--warn"); g.beginPath(); g.moveTo(X(vc), pad); g.lineTo(X(vc), H - pad); g.stroke(); g.setLineDash([]); }
  g.strokeStyle = css("--accent"); g.lineWidth = 2 * d; g.beginPath();
  g.moveTo(X(0), Y(derivedCurve.derived.min_turn_radius_m));
  pts.forEach((p) => g.lineTo(X(p.speed_mps), Y(p.turn_radius_m))); g.stroke();
  g.font = `${11 * d}px system-ui`; g.fillStyle = css("--sub");
  g.fillText(`旋回半径 0–${rMax.toFixed(1)} m（縦）× 速度 0–${vTop.toFixed(1)} m/s（横）`, pad + 2 * d, 12 * d);
}
buildForm();

// ---------- シナリオ（Rust側の sdv_set_scenario に対応）----------
const SCN_PRESETS = {
  fault: { name: "ECU2つ停止", steps: [{ until_s: 20, throttle: 0.7, steer: 0.25 }],
    events: [{ at_s: 3.0, action: "stall", target: "steering" }, { at_s: 4.5, action: "stall", target: "brake" }] },
  bus: { name: "バス断（2〜3秒）", steps: [{ until_s: 20, throttle: 0.8 }],
    events: [{ at_s: 3.0, action: "bus_down" }, { at_s: 4.0, action: "bus_up" }] },
  estop: { name: "E-Stopと解除", steps: [{ until_s: 20, throttle: 1.0 }],
    events: [{ at_s: 2.5, action: "estop" }, { at_s: 4.5, action: "estop_release" }] },
  bad: { steps: [{ until_s: 2, throttle: 3 }, { until_s: 1 }], events: [{ at_s: 1, action: "stall" }] },
};
function showScnMsg(text, ok) { const m = $("scnMsg"); m.textContent = text; m.className = "msg " + (ok ? "ok" : "err"); }
function loadScenarioText(demo) { demo ? wasm.sdv_demo_scenario_json() : wasm.sdv_scenario_json(); $("scnText").value = bufText(); }
function setScenarioMode(on) {
  scenario = on; $("scn").classList.toggle("on", on);
  for (const id of ["thr", "brk", "str"]) $(id).disabled = on;
}
$("scnPlay").addEventListener("click", () => {
  const [p, n] = putText($("scnText").value);
  const r = wasm.sdv_set_scenario(p, n); wasm.sdv_free(p, n);
  if (r === 0) { setScenarioMode(true); setEstop(false); resetSim(); showScnMsg("検証に通ったので、最初から再生します。", true); }
  else if (r === 1) showScnMsg("拒否しました（実行中のシナリオはそのままです）:\n" + bufText(), false);
  else showScnMsg("文字コードが不正です。", false);
});
for (const b of document.querySelectorAll(".scnpreset")) {
  b.addEventListener("click", () => {
    if (b.dataset.p === "demo") loadScenarioText(true); else $("scnText").value = JSON.stringify(SCN_PRESETS[b.dataset.p], null, 2);
    showScnMsg("テキストを入れ替えました。「検証して再生」で反映します。", true);
  });
}

(async () => {
  try {
    const res = await fetch("sdv_core.wasm");
    const { instance } = await WebAssembly.instantiate(await res.arrayBuffer(), {});
    wasm = instance.exports; mem = wasm.memory;
    restoreNvm();
    bootFromNvm();
    loadScenarioText(false);
    requestAnimationFrame(frame);
  } catch (e) {
    const el = $("err"); el.style.display = "block";
    el.textContent = "WASMの読み込みに失敗しました: " + e.message + "（ファイルを直接開かず、HTTP経由で表示してください）";
  }
})();
