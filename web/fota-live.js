// Live FOTA screen: drive the PiCar-X, install FW over FOTA, change a Config number.
// Talks to sdv-demo-server over WebSocket. The car decides; this screen only asks.
"use strict";
const $ = (id) => document.getElementById(id);

const SEND_PERIOD_MS = 50;      // drive commands while the pad is pressed (the car's dead-man is 300 ms)
const ESTOP_PERIOD_MS = 200;    // E-stop keeps being repeated while latched
const MAX_THROTTLE = 0.5;
const STEP_NAMES = { fetch: "取得", verify: "検査", write: "書き込み", restart: "再起動", trial: "試験起動", healthy: "合格", committed: "確定", rolled_back: "元に戻した", rejected: "拒否" };

let ws = null, connected = false, carConnected = false, busy = false, updating = false;
let estopLatched = false, pressed = false, drive = { throttle: 0, steer: 0 };
// ADR-0007: the requested gear. N at start and after E-Stop; the car engages it.
let gear = "N", carGear = null, carGearEngaged = null;
const GEAR_HINTS = { D: "押して上へ = 前へ", R: "押して上へ = 後ろへ", N: "まずギアを選んでください" };
let driveTimer = null, estopTimer = null;

// ---------------------------------------------------------------- connection
const defaultUrl = () => `ws://${location.hostname || "localhost"}:8090/`;
function storedUrl() { try { return localStorage.getItem("sdvLiveServer"); } catch { return null; } }
function storeUrl(url) { try { localStorage.setItem("sdvLiveServer", url); } catch { /* private mode: keep it in memory */ } }
$("serverUrl").value = storedUrl() || defaultUrl();
$("serverUrl").addEventListener("change", () => { storeUrl($("serverUrl").value.trim()); ws?.close(); });

function send(obj) { if (ws && ws.readyState === 1) ws.send(JSON.stringify(obj)); }

function connect() {
  ws = new WebSocket($("serverUrl").value.trim() || defaultUrl());
  ws.onopen = () => { connected = true; send({ role: "ui" }); render(); };
  ws.onclose = () => { connected = false; carConnected = false; stopDriving(false); render(); setTimeout(connect, 1500); };
  ws.onerror = () => {};
  ws.onmessage = (event) => { try { onMessage(JSON.parse(event.data)); } catch { /* ignore a malformed message */ } };
}

function onMessage(m) {
  switch (m.type) {
    case "car": carConnected = !!m.connected; break;
    case "queue": busy = !!m.busy; break;
    case "notice": $("notice").textContent = m.text; break;
    case "status":
      $("activeVersion").textContent = m.active_version ?? "—";
      $("trialVersion").textContent = m.trial_version ?? "なし";
      $("configGen").textContent = String(m.config_generation ?? "—");
      $("speed").textContent = `${(m.speed_estimate ?? 0).toFixed(2)} m/s`;
      // #161: measured by the front ultrasonic sensor, or only predicted from the commands
      $("speedLabel").textContent = m.speed_source === "measured" ? "速度（超音波で測定）" : "速度（予測。測っていない）";
      $("range").textContent = typeof m.range_m === "number" ? `${(m.range_m * 100).toFixed(0)} cm` : "—";
      $("estopState").textContent = m.estop ? "ON" : "OFF";
      carGear = m.gear ?? null;
      carGearEngaged = m.gear_engaged ?? null;
      $("gearNow").textContent = carGear ? `${carGear} / ${carGearEngaged ?? "—"}` : "—";
      powerCeiling = typeof m.max_forward_power_ceiling === "number" ? m.max_forward_power_ceiling : null;
      $("powerNow").textContent = typeof m.max_forward_power === "number" ? m.max_forward_power.toFixed(2) : "—";
      $("powerCeiling").textContent = powerCeiling === null ? "—" : powerCeiling.toFixed(2);
      checkPower();
      showCalibration(m.calibration);
      updating = !!m.updating;
      $("updating").textContent = updating ? "はい" : "いいえ";
      break;
    case "progress":
      addStep(m.step, m.detail);
      if (m.step === "committed" || m.step === "rolled_back") calibrationEdited = false; // show the car's values again
      break;
    case "keys": serverKeys = m.server ?? null; dummyKeys = m.dummy ?? null; break;
  }
  if (m.type === "status" || m.type === "keys") {
    if (m.type === "status") carKeys = m.keys ?? null;
    renderKeys();
  }
  if (m.type === "status") renderDiagnostics(m.diagnostics ?? null);
  render();
}

// ---------------------------------------------------------------- keys (#232)
let serverKeys = null, carKeys = null, dummyKeys = null;

function keyLabel(fingerprint, dummy) {
  if (!fingerprint) return "なし";
  return fingerprint === dummy ? `${fingerprint}（ダミー）` : fingerprint;
}

function renderKeys() {
  const rows = [
    ["Mac", serverKeys?.mac, carKeys ? [carKeys.mac] : null, dummyKeys?.mac],
    ["Config", serverKeys?.config_public, carKeys ? [carKeys.config_public] : null, dummyKeys?.config_public],
    ["Fota", serverKeys?.fota_trusted?.[0], carKeys ? (carKeys.fota_trusted ?? []) : null, dummyKeys?.config_public],
  ];
  let mismatch = false;
  for (const [name, pc, car, dummy] of rows) {
    $(`key${name}Pc`).textContent = serverKeys ? keyLabel(pc, dummy) : "—";
    $(`key${name}Car`).textContent = car === null ? "—" : car.length ? car.map((fp) => keyLabel(fp, dummy)).join(", ") : "なし";
    const cell = $(`key${name}Ok`);
    if (!serverKeys || car === null) { cell.textContent = "—"; cell.className = ""; continue; }
    const same = !!pc && car.includes(pc);
    mismatch ||= !same;
    cell.textContent = same ? "✓ 同じ" : "✗ 違う";
    cell.className = same ? "ok" : "bad";
  }
  const usesDummy = [serverKeys?.mac, carKeys?.mac].includes(dummyKeys?.mac) && !!dummyKeys;
  const messages = [];
  if (mismatch) messages.push("PC と車で鍵が違います。台の上で試すだけなら、PC で server_setup.sh --dummy-keys、Pi で fota_provision.sh --dummy-keys にすると、両方が同じ鍵になります。");
  else if (!carKeys && carConnected) messages.push("車が鍵の指紋を送ってきません（古い車のエージェント）。");
  if (usesDummy) messages.push("ダミーの鍵（リポジトリに載っていて、だれでも使える鍵）です。タイヤを浮かせた台の上だけで使ってください。");
  $("keyMsg").textContent = messages.join("\n");
  $("keyMsg").className = "msg" + (mismatch ? " err" : "");
}

// ---------------------------------------------------------------- car diagnostics (#233)
function diagCell(id, text, ok) {
  const cell = $(id);
  cell.textContent = text;
  cell.className = ok === null ? "" : ok ? "ok" : "bad";
}

function renderDiagnostics(d) {
  if (!d) {
    for (const id of ["diagLauncher", "diagVehicle", "diagVolume", "diagSockets"]) diagCell(id, "—", null);
    $("diagMsg").textContent = carConnected ? "車が診断を送ってきません（古い車のエージェント）。" : "";
    $("diagLog").hidden = true;
    return;
  }
  const hints = [];
  const launcherOk = d.launcher === "active";
  const restarts = typeof d.launcher_restarts === "number" && d.launcher_restarts > 0 ? `（再起動 ${d.launcher_restarts} 回）` : "";
  diagCell("diagLauncher", d.launcher ? `${d.launcher}${restarts}` : "不明", d.launcher ? launcherOk : null);
  if (d.launcher && !launcherOk) hints.push("launcher が動いていません。下のログに理由が出ています。");

  diagCell("diagVehicle", d.vehicle_ready === true ? "READY" : d.vehicle_ready === false ? "応答なし（NOT READY）" : "不明", d.vehicle_ready ?? null);

  diagCell("diagVolume", d.data_volume ? `マウント済み（${d.data_volume}）` : "マウントされていません", !!d.data_volume);
  if (!d.data_volume) hints.push("/var/lib/sdv-fota がマウントされていません。再起動のあとなら、git pull して fota_provision.sh を打ち直すと、つなぎ直しのユニット（sdv-fota-loop）が入ります。");

  const entries = d.socket_dir_entries ?? [];
  const sockets = ["health.sock", "input.sock"].filter((name) => entries.includes(name));
  const ownerOk = d.socket_dir_owner === "sdv-app";
  const owner = d.socket_dir_owner ? `持ち主 ${d.socket_dir_owner}` : "フォルダが無い";
  diagCell("diagSockets", `${owner}、${sockets.length ? sockets.join("・") : "ソケットなし"}`, d.socket_dir_owner ? ownerOk && sockets.length === 2 : false);
  if (d.socket_dir_owner && !ownerOk) hints.push(`/run/sdv-picarx の持ち主が ${d.socket_dir_owner} です（sdv-app のはず）。git pull して fota_provision.sh を打ち直すと直ります。`);

  $("diagMsg").textContent = hints.join("\n");
  $("diagMsg").className = "msg" + (hints.length ? " err" : "");
  const log = d.launcher_log ?? [];
  $("diagLog").textContent = log.join("\n");
  $("diagLog").hidden = log.length === 0 || launcherOk && d.vehicle_ready === true;
}

function addStep(step, detail) {
  const li = document.createElement("li");
  li.className = step;
  const b = document.createElement("b");
  b.textContent = STEP_NAMES[step] ?? step;
  li.append(b, document.createTextNode(detail ?? ""));
  $("timeline").append(li);
}

function render() {
  $("serverState").textContent = connected ? "サーバ: 接続" : "サーバ: 未接続";
  $("serverState").className = "pill " + (connected ? "ok" : "bad");
  $("carState").textContent = carConnected ? "車: 接続" : "車: 未接続";
  $("carState").className = "pill " + (carConnected ? "ok" : "bad");
  const canUpdate = connected && carConnected && !busy;
  for (const id of ["fw10", "fw11", "fwBroken", "fwTampered"]) $(id).disabled = !canUpdate;
  $("sendConfig").disabled = !canUpdate || !configOk;
  $("sendPower").disabled = !canUpdate || !powerOk;
  for (const id of ["sendCalibration", "calMinus", "calPlus"]) $(id).disabled = !canUpdate || !calibrationKnown;
  $("driveState").textContent = estopLatched ? "E-Stop 中" : pressed ? (gear === "N" ? "N では走りません" : `走行中 ${gear} ${drive.throttle.toFixed(2)}`) : updating ? "更新中（走れません）" : "停止中";
  for (const id of ["gearD", "gearN", "gearR"]) {
    $(id).setAttribute("aria-pressed", String($(id).dataset.gear === gear));
    $(id).disabled = !connected || !carConnected || (estopLatched && id !== "gearN");
  }
  $("padHint").innerHTML = `${GEAR_HINTS[gear]}<br>左右 = ステア`;
  // While the car has not engaged the selected gear yet (D <-> R waits for a standstill), say so.
  const waiting = carGear === gear && carGearEngaged && carGearEngaged !== gear;
  $("gearState").textContent = waiting ? `ギア: ${gear}（止まるまで ${carGearEngaged} のまま。走りません）` : `ギア: ${gear}`;
  $("gearState").className = "pill " + (waiting ? "bad" : gear === "N" ? "" : "ok");
}

// ---------------------------------------------------------------- driving
function padValues(event) {
  const r = $("pad").getBoundingClientRect();
  const x = Math.min(Math.max((event.clientX - r.left) / r.width, 0), 1);
  const y = Math.min(Math.max((event.clientY - r.top) / r.height, 0), 1);
  $("knob").style.left = `${x * 100}%`;
  $("knob").style.top = `${y * 100}%`;
  // bottom 15 % of the pad is "stopped"; above it the throttle grows to MAX_THROTTLE at the top
  const throttle = Math.max(0, (0.85 - y) / 0.85) * MAX_THROTTLE;
  return { throttle: Math.round(throttle * 100) / 100, steer: Math.round((x * 2 - 1) * 100) / 100 };
}

function sendDrive() { send({ op: "drive", throttle: drive.throttle, steer: drive.steer, estop: estopLatched, gear }); }

function selectGear(next) {
  if (estopLatched && next !== "N") return;
  gear = next;
  sendDrive(); // the car keeps the gear, so one command is enough while the pad is not pressed
  render();
}
for (const id of ["gearD", "gearN", "gearR"]) $(id).addEventListener("click", () => selectGear($(id).dataset.gear));

function startDriving(event) {
  if (!connected || !carConnected) return;
  pressed = true;
  $("pad").classList.add("active");
  $("pad").setPointerCapture?.(event.pointerId);
  drive = padValues(event);
  sendDrive();
  clearInterval(driveTimer);
  driveTimer = setInterval(sendDrive, SEND_PERIOD_MS);
  render();
}

function stopDriving(sendStop = true) {
  if (!pressed) return;
  pressed = false;
  clearInterval(driveTimer);
  drive = { throttle: 0, steer: 0 };
  $("pad").classList.remove("active");
  $("knob").style.left = "50%";
  $("knob").style.top = "85%";
  if (sendStop) sendDrive();
  render();
}

$("pad").addEventListener("pointerdown", startDriving);
$("pad").addEventListener("pointermove", (e) => { if (pressed) drive = padValues(e); });
for (const type of ["pointerup", "pointercancel", "lostpointercapture"]) $("pad").addEventListener(type, () => stopDriving());
document.addEventListener("visibilitychange", () => { if (document.hidden) stopDriving(); });
window.addEventListener("blur", () => stopDriving());

$("estop").addEventListener("click", () => {
  estopLatched = true;
  gear = "N"; // the car returns to N on E-Stop; the driver selects D or R again after the release
  stopDriving(false);
  sendDrive();
  clearInterval(estopTimer);
  estopTimer = setInterval(sendDrive, ESTOP_PERIOD_MS);
  render();
});
$("release").addEventListener("click", () => {
  estopLatched = false;
  clearInterval(estopTimer);
  sendDrive();
  render();
});

// ---------------------------------------------------------------- FW
for (const id of ["fw10", "fw11", "fwBroken", "fwTampered"]) {
  $(id).addEventListener("click", () => {
    $("timeline").textContent = "";
    $("notice").textContent = "";
    send({ op: "install", variant: $(id).dataset.variant });
  });
}

// ---------------------------------------------------------------- Config (checked with sdv_core.wasm first)
let wasm = null, configOk = false;
const ADR0003_RANGE_RAD = [0.05, 0.6]; // used only if the WebAssembly cannot load

function checkConfig() {
  const degrees = Number($("steerDeg").value);
  const rad = degrees * Math.PI / 180;
  const json = JSON.stringify({ schema: 1, steering: { max_steer_angle_rad: rad } });
  let ok, message;
  if (!Number.isFinite(degrees)) {
    ok = false; message = "数字を入れてください";
  } else if (wasm) {
    const bytes = new TextEncoder().encode(json);
    const p = wasm.sdv_alloc(bytes.length);
    new Uint8Array(wasm.memory.buffer, p, bytes.length).set(bytes);
    const result = wasm.sdv_derived_json_for(p, bytes.length);
    wasm.sdv_free(p, bytes.length);
    const text = new TextDecoder().decode(new Uint8Array(wasm.memory.buffer, wasm.sdv_buf_ptr(), wasm.sdv_buf_len()).slice());
    ok = result === 0;
    if (ok) {
      const radius = JSON.parse(text).derived?.min_turn_radius_m;
      message = `車と同じ検査に合格。最小回転半径 ${radius?.toFixed(2)} m`;
    } else {
      message = `範囲外（車も拒否します）: ${text}`;
    }
  } else {
    ok = rad >= ADR0003_RANGE_RAD[0] && rad <= ADR0003_RANGE_RAD[1];
    message = ok ? "範囲内（WebAssembly を読めないので、簡易の検査）" : "範囲外（車も拒否します）";
  }
  configOk = ok;
  $("configMsg").textContent = message;
  $("configMsg").className = "msg" + (ok ? "" : " err");
  render();
  return { ok, rad };
}
$("steerDeg").addEventListener("input", checkConfig);
$("sendConfig").addEventListener("click", () => {
  const { ok, rad } = checkConfig();
  if (!ok) return;
  $("timeline").textContent = "";
  $("notice").textContent = "";
  send({ op: "config", max_steer_angle_rad: rad });
});

// ---------------------------------------------------------------- drive power limit (ADR-0006)
let powerCeiling = null, powerOk = false;

/** 0 < value <= the car's ceiling (the car checks again; this only avoids sending a refused value). */
function checkPower() {
  const value = Number($("powerLimit").value);
  let ok = Number.isFinite(value) && value > 0 && value <= 1, message = "";
  if (!ok) message = "0 より大きく 1 以下の数にしてください";
  else if (powerCeiling === null) { ok = false; message = "車の天井がまだ分かりません（車とつながると表示します）"; }
  else if (value > powerCeiling + 1e-9) { ok = false; message = `この車の天井 ${powerCeiling.toFixed(2)} より上です。上げるには、Pi で天井を変えて入れ直します（手順書）`; }
  powerOk = ok;
  $("powerMsg").textContent = message;
  $("powerMsg").className = "msg" + (ok ? "" : " err");
  return { ok, value };
}
$("powerLimit").addEventListener("input", () => { checkPower(); render(); });
$("sendPower").addEventListener("click", () => {
  const { ok, value } = checkPower();
  if (!ok) return;
  $("timeline").textContent = "";
  $("notice").textContent = "";
  send({ op: "power", max_forward_power: value });
});

// ---------------------------------------------------------------- calibration (#235)
// The car's values fill the form until the form is edited; after a commit or a rollback, the
// car's values come back.
let calibrationKnown = false, calibrationEdited = false;
const CAL_INPUTS = ["calCenter", "calSwing", "calDirection", "calLeftHigh", "calRightHigh"];

function showCalibration(c) {
  if (!c || typeof c.steering_center_degrees !== "number") {
    calibrationKnown = false;
    for (const id of ["calNow", "calSwingNow", "calMotorNow"]) $(id).textContent = "—";
    return;
  }
  calibrationKnown = true;
  const hl = (v) => (v ? "High" : "Low");
  $("calNow").textContent = `${c.steering_center_degrees}°`;
  $("calSwingNow").textContent = `${c.max_steering_servo_degrees}° / ${c.steering_direction}`;
  $("calMotorNow").textContent = `${hl(c.left_forward_high)}・${hl(c.right_forward_high)}`;
  if (calibrationEdited) return;
  $("calCenter").value = String(c.steering_center_degrees);
  $("calSwing").value = String(c.max_steering_servo_degrees);
  $("calDirection").value = c.steering_direction < 0 ? "-1" : "1";
  $("calLeftHigh").value = String(!!c.left_forward_high);
  $("calRightHigh").value = String(!!c.right_forward_high);
}

/** The vehicle host's own check (sdv-picarx Calibration::is_valid); the car checks again. */
function checkCalibration() {
  const center = Number($("calCenter").value), swing = Number($("calSwing").value);
  const direction = Number($("calDirection").value);
  let message = "";
  if (!Number.isFinite(center) || !Number.isFinite(swing)) message = "中立と振れ幅は数にしてください";
  else if (swing <= 0) message = "振れ幅は 0 より大きくしてください";
  else if (Math.abs(center) + swing > 90) message = "中立の絶対値と振れ幅の和は 90° までです";
  const ok = message === "";
  $("calMsg").textContent = message;
  $("calMsg").className = "msg" + (ok ? "" : " err");
  return {
    ok,
    op: {
      op: "calibration", steering_center_degrees: center, max_steering_servo_degrees: swing,
      steering_direction: direction, left_forward_high: $("calLeftHigh").value === "true",
      right_forward_high: $("calRightHigh").value === "true",
    },
  };
}
function sendCalibration() {
  const { ok, op } = checkCalibration();
  if (!ok) return;
  $("timeline").textContent = "";
  $("notice").textContent = "";
  send(op);
}
for (const id of CAL_INPUTS) $(id).addEventListener("input", () => { calibrationEdited = true; checkCalibration(); });
for (const [id, step] of [["calMinus", -1], ["calPlus", 1]]) {
  $(id).addEventListener("click", () => {
    calibrationEdited = true;
    $("calCenter").value = String(Number($("calCenter").value) + step);
    sendCalibration();
  });
}
$("sendCalibration").addEventListener("click", sendCalibration);

async function loadWasm() {
  try {
    const response = await fetch("sdv_core.wasm");
    if (!response.ok) throw new Error(String(response.status));
    const { instance } = await WebAssembly.instantiate(await response.arrayBuffer(), {});
    wasm = instance.exports;
  } catch {
    wasm = null; // the simple range check above is used instead
  }
  window.__wasmReady = wasm !== null;
  checkConfig();
}

render();
loadWasm();
if (location.protocol === "https:") {
  // A secure page cannot open ws:// to the house network (mixed content), so don't try.
  $("notice").textContent = "この画面は https で開かれているため、家のネットワークの車にはつながりません。更新サーバ（sdv-demo-server）の http://<PC のアドレス>:8080/ から開いてください。";
} else {
  connect();
}
