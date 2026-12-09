// The "browser" of tools/demo/local_check.sh: presses the screen's buttons over the server's
// WebSocket and checks what the car agent reports. Node 22 or newer (global WebSocket).
import { readFileSync } from "node:fs";

const [url, lastInputPath] = process.argv.slice(2);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const messages = [];
const ws = new WebSocket(url);
ws.onmessage = (e) => messages.push(JSON.parse(e.data));
await new Promise((resolve, reject) => { ws.onopen = resolve; ws.onerror = reject; });
ws.send(JSON.stringify({ role: "ui" }));
const send = (op) => ws.send(JSON.stringify(op));
const lastInput = () => JSON.parse(readFileSync(lastInputPath, "utf8"));
let failures = 0;
const check = (name, ok, detail = "") => {
  console.log(`${ok ? "PASS" : "FAIL"} ${name}${detail ? ` — ${detail}` : ""}`);
  if (!ok) failures++;
};
async function waitFor(predicate, ms) {
  const end = Date.now() + ms;
  while (Date.now() < end) { const found = messages.find(predicate); if (found) return found; await sleep(50); }
  return null;
}
async function update(op, ms = 25_000) {
  messages.length = 0;
  send(op);
  const end = await waitFor((m) => m.type === "progress" && ["committed", "rolled_back", "rejected"].includes(m.step) || m.type === "notice", ms);
  const steps = messages.filter((m) => m.type === "progress").map((m) => m.step);
  await waitFor((m) => m.type === "queue" && m.busy === false, 2000);
  return { end, steps };
}
const status = () => [...messages].reverse().find((m) => m.type === "status");

check("the car is connected", !!(await waitFor((m) => m.type === "car" && m.connected, 5000)));
check("the car reports its status", !!(await waitFor((m) => m.type === "status", 5000)));
const keys = messages.find((m) => m.type === "keys");
const carKeys = status()?.keys;
check("the PC and the car report the same key fingerprints (#232)",
  !!keys && !!carKeys && keys.server.mac === carKeys.mac && keys.server.config_public === carKeys.config_public
    && carKeys.fota_trusted.includes(keys.server.fota_trusted[0]),
  JSON.stringify({ server: keys?.server, car: carKeys }));

const diagnosed = await waitFor((m) => m.type === "status" && m.diagnostics, 8000);
check("the car reports its diagnostics (#233)", !!diagnosed && Array.isArray(diagnosed.diagnostics.socket_dir_entries),
  JSON.stringify(diagnosed?.diagnostics));

// driving: held for 300 ms, then let go
send({ op: "drive", throttle: 0.3, steer: 0, estop: false });
await sleep(200);
check("the car starts in N: a drive command without a gear does not move it", lastInput().gear === "N" && lastInput().vehicle.v === 0, JSON.stringify({ gear: lastInput().gear, v: lastInput().vehicle.v }));
for (let i = 0; i < 6; i++) { send({ op: "drive", throttle: 0.3, steer: 0.2, estop: false, gear: "D" }); await sleep(50); }
const driving = lastInput();
check("driving reaches the vehicle input", Math.abs(driving.throttle - 0.3) < 1e-6 && Math.abs(driving.steer - 0.2) < 1e-6 && driving.gear === "D", JSON.stringify({ throttle: driving.throttle, steer: driving.steer, gear: driving.gear }));
check("the speed estimate rises while driving", driving.vehicle.v > 0, `v=${driving.vehicle.v.toFixed(3)}`);
const moving = await update({ op: "install", variant: "1.1" }, 5000);
check("an update is refused while the car moves", moving.end?.step === "rejected", moving.end?.detail);
await sleep(600);
check("the dead-man stops the car when commands stop", lastInput().throttle === 0);
await sleep(2500);

let r = await update({ op: "install", variant: "1.1" });
check("v1.1 installs and commits", r.end?.step === "committed", r.steps.join(" → "));
const committed = r.end?.detail?.match(/1\.\d+\.0/)?.[0];
await sleep(1200);
check("the car reports the committed version", !!committed && status()?.active_version === committed, `${status()?.active_version} (committed ${committed})`);

r = await update({ op: "install", variant: "broken" });
check("the broken version rolls back", r.end?.step === "rolled_back", r.steps.join(" → "));

r = await update({ op: "install", variant: "tampered" });
check("a tampered package is rejected", r.end?.step === "rejected", r.end?.detail);

r = await update({ op: "config", max_steer_angle_rad: 0.3 });
check("a Config in range commits", r.end?.step === "committed", r.steps.join(" → "));

r = await update({ op: "config", max_steer_angle_rad: 5.0 }, 3000);
check("a Config out of range is not sent", r.end?.type === "notice", r.end?.text);

await waitFor((m) => m.type === "status", 5000); // update() cleared the messages
check("the car reports its drive power limit and ceiling", status()?.max_forward_power === 0.3 && status()?.max_forward_power_ceiling === 0.6,
  `${status()?.max_forward_power} / ${status()?.max_forward_power_ceiling}`);
r = await update({ op: "power", max_forward_power: 0.45 });
check("a drive power limit under the ceiling commits", r.end?.step === "committed", r.steps.join(" → "));
await waitFor((m) => m.type === "status" && m.max_forward_power === 0.45, 5000);
check("the car reports the new limit", status()?.max_forward_power === 0.45, String(status()?.max_forward_power));
r = await update({ op: "power", max_forward_power: 0.9 });
check("a drive power limit above the car's ceiling is refused by the car", r.end?.step === "rejected", r.end?.detail);

await waitFor((m) => m.type === "status", 5000);
check("the car reports its calibration", status()?.calibration?.steering_center_degrees === 0 && status()?.calibration?.right_forward_high === false,
  JSON.stringify(status()?.calibration));
const calibration = { steering_center_degrees: -3, max_steering_servo_degrees: 25, steering_direction: 1,
  left_forward_high: false, right_forward_high: true };
r = await update({ op: "calibration", ...calibration });
check("a calibration in range commits and is written back to the calibration file",
  r.end?.step === "committed" && /にも書きました/.test(r.end?.detail), r.steps.join(" → ") + " / " + r.end?.detail);
await waitFor((m) => m.type === "status" && m.calibration?.steering_center_degrees === -3, 5000);
check("the car reports the new calibration", status()?.calibration?.max_steering_servo_degrees === 25, JSON.stringify(status()?.calibration));
r = await update({ op: "calibration", ...calibration, steering_center_degrees: 80 });
check("a calibration out of range is refused by the car", r.end?.step === "rejected", r.end?.detail);
r = await update({ op: "calibration", ...calibration, steering_direction: 0 }, 3000);
check("a calibration with a bad direction is not sent", r.end?.type === "notice", r.end?.text);

send({ op: "drive", throttle: 0, steer: 0, estop: true });
await sleep(300);
check("E-stop reaches the vehicle input and latches", lastInput().estop === true);
await sleep(600);
check("E-stop stays after the dead-man time", lastInput().estop === true);
send({ op: "drive", throttle: 0, steer: 0, estop: false, gear: "R" });
await sleep(300);
check("E-stop is released on request", lastInput().estop === false);
check("after an E-stop the car stays in N until N is selected again", lastInput().gear === "N", lastInput().gear);

// reversing (ADR-0007): N, then R, held for 300 ms
send({ op: "drive", throttle: 0, steer: 0, estop: false, gear: "N" });
await sleep(100);
for (let i = 0; i < 6; i++) { send({ op: "drive", throttle: 0.3, steer: 0, estop: false, gear: "R" }); await sleep(50); }
check("R reaches the vehicle input and the speed estimate goes negative", lastInput().gear === "R" && lastInput().vehicle.v < 0, `gear=${lastInput().gear} v=${lastInput().vehicle.v.toFixed(3)}`);
await waitFor((m) => m.type === "status" && m.gear === "R" && m.gear_engaged === "R", 3000);
check("the car reports the requested and the engaged gear", status()?.gear === "R" && status()?.gear_engaged === "R", `${status()?.gear} / ${status()?.gear_engaged}`);

ws.close();
console.log(failures ? `${failures} check(s) failed` : "all checks passed");
process.exit(failures ? 1 : 0);
