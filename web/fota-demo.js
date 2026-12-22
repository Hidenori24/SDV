"use strict";
// FOTA demo. The car, the ECUs and every decision about an update run in sdv_core.wasm (Rust); this page
// passes the driver's input and the chosen package on and shows what comes back.

const $ = (id) => document.getElementById(id);
const STEERING = 2; // ECU number of the update functions
const TICK_S = 0.01;
const OUT = { x: 1, y: 2, yaw: 3, v: 4, steerCmd: 12, state: 14 };
const SAFETY = ["NORMAL", "DEGRADED", "E-STOP"];
const GEAR = { N: 0, D: 1 };
// The packages are not in packages/: sdv-demo-server serves the ones for the real car under that path.
const PACKAGES = "sim-packages";
const TRANSFER_DELAY_TICKS = 30; // slow enough to watch the blocks arrive

// Driver's input over the course: until [s], throttle, brake, steer (model sign: + is left).
const COURSE = [
  [1.5, 0.5, 0, 0],
  [2.5, 0.12, 0, 0.6],
  [4, 0.12, 0, -0.6],
  [5, 0.12, 0, 0.6],
  [6, 0.12, 0, 0],
  [7, 0, 0.6, 0],
];
const COURSE_S = COURSE.at(-1)[0];

const EVENT_TEXT = {
  requested: "VCU が更新を始めました",
  refused: "VCU が断りました",
  receiving: "ECU が受信を始めました",
  staged: "検証に合格し、使っていない側に書きました",
  trial_started: "新しいソフトで試験起動しました。VCU が 2 秒見ています",
  committed: "確定しました",
  rolled_back: "元のソフトに戻しました",
  rejected: "ECU が拒否しました。元のソフトのままです",
  aborted: "中止しました。元のソフトのままです",
};
const CODE_TEXT = {
  NOT_STOPPED: "車が止まっていない",
  SAFETY_NOT_NORMAL: "Safety が NORMAL ではない",
  BUSY: "ほかの更新の途中",
  HASH_MISMATCH: "中身が署名したときと違う",
  SIGNATURE_INVALID: "署名が合わない",
  UNKNOWN_KEY: "知らない鍵",
  DOWNGRADE: "今の版より新しくない",
  ROLLBACK_BLOCKED: "セキュリティ版が古い",
  INCOMPATIBLE: "この ECU に合わない",
  BOOT_FAILED: "起動しなかった",
  TIMEOUT: "時間切れ",
  ABORTED: "VCU が中止した",
};
const FINAL = ["refused", "committed", "rolled_back", "rejected", "aborted"];

let wasm;
let estop = false;
let course = null; // { t, origin, run } while driving
let runs = []; // the last two completed runs, newest last
let view = null; // sdv_update_status_json
let events = []; // sdv_update_log_jsonl
let shownLog = null;
let lastFrame = 0;
let owedTicks = 0;

// ---------------------------------------------------------------- WASM

const out = () => new Float32Array(wasm.memory.buffer, wasm.sdv_out_ptr(), wasm.sdv_out_len());
const buffer = () => new TextDecoder().decode(new Uint8Array(wasm.memory.buffer, wasm.sdv_buf_ptr(), wasm.sdv_buf_len()));

/** Call f(pointer, length) with a copy of the bytes in WASM memory. */
function withBytes(bytes, f) {
  const p = wasm.sdv_alloc(bytes.length);
  new Uint8Array(wasm.memory.buffer, p, bytes.length).set(bytes);
  try { return f(p, bytes.length); } finally { wasm.sdv_free(p, bytes.length); }
}
const withText = (text, f) => withBytes(new TextEncoder().encode(text), f);

async function fetchBytes(path) {
  const response = await fetch(path);
  if (!response.ok) throw new Error(`${path}: ${response.status}`);
  return new Uint8Array(await response.arrayBuffer());
}

async function load() {
  wasm = (await WebAssembly.instantiate(await fetchBytes("sdv_core.wasm"), {})).instance.exports;
  const names = [...document.querySelectorAll('input[name="package"]')].map((input) => input.value);
  await Promise.all(names.map(async (name) => {
    const bytes = await fetchBytes(`${PACKAGES}/${name}.sdvf`);
    withText(name, (n, nLen) => withBytes(bytes, (p, pLen) => wasm.sdv_update_add_package(n, nLen, p, pLen)));
  }));
  reset();
  requestAnimationFrame(frame);
}

// ---------------------------------------------------------------- simulation

function reset() {
  wasm.sdv_reset();
  wasm.sdv_use_scenario(0);
  estop = false;
  course = null;
  runs = [];
  $("cutChannel").checked = false;
  applyChannel();
  step(1);
  refresh();
}

function applyChannel() {
  wasm.sdv_set_update_channel(TRANSFER_DELAY_TICKS, 0, $("cutChannel").checked ? 1 : 0);
}

function step(ticks) {
  for (let i = 0; i < ticks; i += 1) {
    const [, throttle, brake, steer] = (course && COURSE.find(([until]) => course.t < until)) ?? [0, 0, 0, 0];
    wasm.sdv_set_gear(course ? GEAR.D : GEAR.N);
    wasm.sdv_set_input(throttle, brake, steer);
    wasm.sdv_step(1);
    if (course) record();
  }
}

/** Add the car's state to the run, relative to where it started, and end the run at the end of the course. */
function record() {
  const o = out();
  const { origin, run } = course;
  const dx = o[OUT.x] - origin.x, dy = o[OUT.y] - origin.y;
  const cos = Math.cos(origin.yaw), sin = Math.sin(origin.yaw);
  run.points.push({
    t: course.t,
    x: dx * cos + dy * sin,
    y: dy * cos - dx * sin,
    yaw: o[OUT.yaw] - origin.yaw,
    steer: o[OUT.steerCmd],
  });
  course.t += TICK_S;
  if (estop) course = null; // an interrupted run is not comparable
  else if (course.t >= COURSE_S && o[OUT.v] === 0) {
    runs = [...runs.slice(-1), run];
    course = null;
  }
}

function frame(now) {
  // A tab that was in the background goes on where it was instead of catching up.
  owedTicks += Math.min(now - lastFrame, 100) / 1000 / TICK_S * Number($("speed").value);
  lastFrame = now;
  const ticks = Math.floor(owedTicks);
  owedTicks -= ticks;
  step(ticks);
  refresh();
  requestAnimationFrame(frame);
}

// ---------------------------------------------------------------- display

function refresh() {
  wasm.sdv_update_status_json();
  view = JSON.parse(buffer());
  wasm.sdv_update_log_jsonl();
  const log = buffer();
  events = log.split("\n").filter(Boolean).map((line) => JSON.parse(line));
  renderDrive();
  if (log !== shownLog) {
    shownLog = log;
    renderLog();
    renderCheck();
  }
  renderUpdate();
  renderSlots();
}

function setText(element, text) {
  if (element.textContent !== text) element.textContent = text; // do not disturb screen readers every frame
}

function renderDrive() {
  const o = out();
  const safety = SAFETY[o[OUT.state]] ?? "?";
  const moving = o[OUT.v] !== 0;
  const what = view.in_progress ? "停車中 · 更新中" : moving ? "走行中" : "停車中";
  setText($("driveState"), safety === "NORMAL" ? what : `${what} · ${safety}`);
  $("driveState").classList.toggle("moving", moving);
  $("driveState").classList.toggle("bad", safety !== "NORMAL");
  setText($("driveSpeed"), `${(Math.abs(o[OUT.v]) * 3.6).toFixed(1)} km/h`);
  setText($("software"), `ステアリング ECU v${steering().active_version}`);
  $("drive").disabled = Boolean(course) || view.in_progress || estop || moving || safety !== "NORMAL";
  $("estop").disabled = false;
  $("estop").setAttribute("aria-pressed", String(estop));
  setText($("estop"), estop ? "E-STOP を解除" : "E-STOP");

  const [before, after] = shownRuns();
  setText($("legendOld"), before ? `前の走行（v${before.version}）` : "前の走行");
  setText($("legendNew"), after ? `今回の走行（v${after.version}）` : "今回の走行");
  setText($("routeDelta"), !after ? "まず 1 回走ってください。"
    : course ? "走行中です。"
      : !before ? "更新してから、もう一度走ると、違いを比べられます。"
        : `同じ操作での軌跡のずれは、最大 ${routeDifference(before, after).toFixed(2)} m です。`);
  drawScene(before, after);
  drawSteerChart(before, after);
}

const steering = () => view.ecus[STEERING];

/** [previous, current]; the run under way counts as the current one. */
function shownRuns() {
  const all = course ? [...runs, course.run] : runs;
  return all.length > 1 ? all.slice(-2) : [undefined, all[0]];
}

function routeDifference(first, second) {
  const count = Math.min(first.points.length, second.points.length);
  let max = 0;
  for (let i = 0; i < count; i += 1) {
    max = Math.max(max, Math.hypot(first.points[i].x - second.points[i].x, first.points[i].y - second.points[i].y));
  }
  return max;
}

const reason = (code) => (code ? `（${CODE_TEXT[code] ?? "理由"}: ${code}）` : "");

function renderLog() {
  $("eventLog").replaceChildren(...events.map((event) => {
    const item = document.createElement("li");
    const versions = event.event === "rolled_back" ? ` v${event.from_version}` : event.to_version ? ` v${event.from_version} → v${event.to_version}` : "";
    item.dataset.event = event.event;
    item.textContent = `${event.t.toFixed(2)} s  ${EVENT_TEXT[event.event] ?? event.event}${versions}${reason(event.detail)}`;
    return item;
  }));
  $("eventLog").scrollTop = $("eventLog").scrollHeight;
}

/** The events of the latest request, or the single refusal. */
function latestAttempt() {
  const start = events.findLastIndex((event) => event.event === "requested" || event.event === "refused");
  return start < 0 ? [] : events.slice(start);
}

function renderUpdate() {
  const attempt = latestAttempt();
  const names = attempt.map((event) => event.event);
  const last = attempt.at(-1);
  // A step is done when the event after it has been seen.
  const reached = names.includes("committed") ? 6 : names.includes("trial_started") ? 4 : names.includes("staged") ? 3
    : view.blocks && view.blocks[0] === view.blocks[1] ? 2 : names.includes("requested") ? 1 : 0;
  const failed = last && FINAL.includes(last.event) && last.event !== "committed";
  const failedStep = !failed ? -1 : last.event === "rejected" ? 2 : reached;
  document.querySelectorAll(".flowstep").forEach((element, index) => {
    element.classList.toggle("done", index < (failed ? failedStep : reached));
    element.classList.toggle("current", view.in_progress && !failed && index === reached);
    element.classList.toggle("failed", index === failedStep);
  });
  const percent = view.blocks ? Math.round((100 * view.blocks[0]) / view.blocks[1]) : names.includes("staged") || last?.event === "rejected" ? 100 : 0;
  $("progressFill").style.width = `${percent}%`;
  $("progress").setAttribute("aria-valuenow", String(percent));

  let message = "パッケージを選んで、停車中に更新してください。";
  if (last?.event === "receiving" && view.blocks) message = `転送中: ${view.blocks[0]} / ${view.blocks[1]} ブロック${$("cutChannel").checked ? "（通信が切れています）" : ""}`;
  else if (last?.event === "staged" && steering().error) message = `起動に失敗したので、元のソフトで起動し直しています${reason(steering().error)}`;
  else if (last) message = `${EVENT_TEXT[last.event]}${reason(last.detail)}`;
  setText($("status"), message);
  $("status").className = `status${failed ? " fail" : last?.event === "committed" ? " ok" : ""}`;

  $("runUpdate").disabled = false;
  $("cancelUpdate").disabled = !view.in_progress;
  $("reset").disabled = Boolean(course);
}

/** What the slot that is not active holds, told from the log. */
function otherSlot() {
  const last = events.findLast((event) => ["staged", "committed", "rolled_back"].includes(event.event));
  if (!last) return "空";
  return last.event === "committed" ? `v${last.from_version} · 前のソフト` : `v${last.to_version} · 使わない`;
}

function renderSlots() {
  const ecu = steering();
  for (const slot of ["A", "B"]) {
    const card = $(`slot${slot}`);
    const active = slot === ecu.active_slot;
    const trial = !active && Boolean(ecu.trial_version);
    card.classList.toggle("active", active);
    card.classList.toggle("trial", trial);
    setText(card.querySelector(".slotstate"), active ? "使用中" : trial ? "試験中" : "予備");
    setText(card.querySelector("p"), active ? `v${ecu.active_version}` : trial ? `v${ecu.trial_version}` : otherSlot());
  }
  setText($("activeSummary"), `使用中: Slot ${ecu.active_slot} · v${ecu.active_version}`);
}

const selected = () => document.querySelector('input[name="package"]:checked').value;

/** Ask the ECU's own checks about the selected package, without sending it. */
function renderCheck() {
  withText(selected(), (p, n) => wasm.sdv_update_check(STEERING, p, n));
  const { error, version } = JSON.parse(buffer());
  setText($("check"), error ? `事前の確認: 送ると拒否されます${reason(error)}` : `事前の確認: 署名・中身・版は正しい（v${version}）。動くかどうかは、試験起動で分かります。`);
}

const cssValue = (name) => getComputedStyle(document.documentElement).getPropertyValue(name).trim();

function drawScene(before, after) {
  const canvas = $("driveCanvas");
  const { width, height } = canvas.getBoundingClientRect();
  if (!width || !height) return;
  const dpr = window.devicePixelRatio || 1;
  canvas.width = Math.round(width * dpr);
  canvas.height = Math.round(height * dpr);
  const ctx = canvas.getContext("2d");
  ctx.scale(dpr, dpr);

  // A fixed frame around the course, wide enough for every software here.
  const scale = Math.min((width - 60) / 8, (height - 50) / 4);
  const toCanvas = ({ x, y }) => [width / 2 + (x - 3.6) * scale, height / 2 - (y - 1.2) * scale];
  ctx.lineWidth = 3;
  ctx.lineJoin = "round";
  for (const [run, color] of [[before, cssValue("--sub")], [after, cssValue("--accent")]]) {
    if (!run) continue;
    ctx.beginPath();
    run.points.forEach((point) => ctx.lineTo(...toCanvas(point)));
    ctx.strokeStyle = color;
    ctx.stroke();
  }

  const car = after?.points.at(-1) ?? { x: 0, y: 0, yaw: 0 };
  ctx.save();
  ctx.translate(...toCanvas(car));
  ctx.rotate(-car.yaw);
  ctx.fillStyle = estop ? cssValue("--bad") : cssValue("--accent");
  ctx.beginPath();
  ctx.moveTo(18, 0);
  ctx.lineTo(8, -9);
  ctx.lineTo(-14, -9);
  ctx.lineTo(-14, 9);
  ctx.lineTo(8, 9);
  ctx.fill();
  ctx.restore();
}

function drawSteerChart(before, after) {
  const left = 46, right = 12, top = 24, bottom = 26, w = 640, h = 200, maxRad = 0.3;
  const x = (t) => left + (t / COURSE_S) * (w - left - right);
  const y = (rad) => top + ((maxRad - rad) / (2 * maxRad)) * (h - top - bottom);
  const lines = [-0.2, 0, 0.2].map((rad) => `<line x1="${left}" y1="${y(rad)}" x2="${w - right}" y2="${y(rad)}" stroke="var(--line)"/><text x="${left - 6}" y="${y(rad) + 4}" text-anchor="end" fill="var(--sub)" font-size="11">${rad.toFixed(1)}</text>`);
  const ticks = [0, 2, 4, 6].map((t) => `<text x="${x(t)}" y="${h - 8}" text-anchor="middle" fill="var(--sub)" font-size="11">${t} s</text>`);
  const path = (run, color) => (run?.points.length ? `<polyline fill="none" stroke="${color}" stroke-width="2.5" stroke-linejoin="round" points="${run.points.filter((p, i) => i % 5 === 0 && p.t <= COURSE_S).map((p) => `${x(p.t).toFixed(1)},${y(p.steer).toFixed(1)}`).join(" ")}"/>` : "");
  $("steerChart").innerHTML = `<text x="${left}" y="14" fill="var(--sub)" font-size="12">ECU が出した舵角 [rad]（+ は左）</text>${lines.join("")}${ticks.join("")}${path(before, "var(--sub)")}${path(after, "var(--accent)")}`;
}

// ---------------------------------------------------------------- controls

$("drive").addEventListener("click", () => {
  const o = out();
  course = { t: 0, origin: { x: o[OUT.x], y: o[OUT.y], yaw: o[OUT.yaw] }, run: { version: steering().active_version, points: [] } };
});
$("estop").addEventListener("click", () => {
  estop = !estop;
  wasm.sdv_set_estop(estop ? 1 : 0);
});
$("runUpdate").addEventListener("click", () => withText(selected(), (p, n) => wasm.sdv_update_start(STEERING, p, n)));
$("cancelUpdate").addEventListener("click", () => wasm.sdv_update_cancel());
$("cutChannel").addEventListener("change", applyChannel);
$("reset").addEventListener("click", reset);
document.querySelectorAll('input[name="package"]').forEach((input) => input.addEventListener("change", renderCheck));

load().catch((error) => {
  $("status").className = "status fail";
  $("status").textContent = `シミュレータを読み込めませんでした（${error.message}）。ローカルで開くときは web/README.md の手順で sdv_core.wasm を用意し、http で配信してください。`;
  $("driveState").textContent = "停止";
});
