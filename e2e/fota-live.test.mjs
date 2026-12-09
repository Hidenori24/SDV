// Smoke tests for the live FOTA screen (web/fota-live.html). The server and the car are faked:
// a WebSocket stub in the page records what the screen sends and lets the test play the car.
import { test, before, after } from "node:test";
import assert from "node:assert/strict";
import { startServer, launchBrowser, openPage, text } from "./helpers.mjs";

let server, browser;
before(async () => { server = await startServer(); browser = await launchBrowser(); });
after(async () => { await browser?.close(); await server?.close(); });

// Replaces window.WebSocket before the page loads. Each socket records sent messages in window.__sent
// and can be driven from the test through window.__ws.
const FAKE_WS = `
  window.__sent = [];
  class FakeWebSocket {
    constructor(url) { this.url = url; this.readyState = 0; window.__ws = this;
      setTimeout(() => { if (window.__refuse) { this.readyState = 3; this.onclose?.({}); return; }
        this.readyState = 1; this.onopen?.({}); }, 10); }
    send(text) { window.__sent.push(JSON.parse(text)); }
    close() { this.readyState = 3; this.onclose?.({}); }
    emit(obj) { this.onmessage?.({ data: JSON.stringify(obj) }); }
  }
  FakeWebSocket.OPEN = 1;
  window.WebSocket = FakeWebSocket;`;

async function withPage(fn, { refuse = false } = {}) {
  const context = await browser.newContext({ viewport: { width: 1100, height: 1500 } });
  await context.addInitScript(`${FAKE_WS}; window.__refuse = ${refuse};`);
  const page = await context.newPage();
  const errors = [];
  page.on("pageerror", (e) => errors.push(e.message));
  page.on("console", (m) => { if (m.type() === "error" && !/favicon\.ico/.test(m.location().url ?? "")) errors.push(m.text()); });
  await page.goto(server.url + "fota-live.html");
  try { await fn(page); assert.deepEqual(errors, [], "no console or page errors"); } finally { await context.close(); }
}

test("fota-live shows car disconnected without server", () =>
  withPage(async (page) => {
    await page.waitForFunction(() => document.getElementById("serverState").textContent.includes("未接続"), null, { timeout: 5000 });
    assert.equal(await page.locator("#fw10").isDisabled(), true, "update buttons are off while nothing is connected");
  }, { refuse: true }));

test("drive pad sends only while pressed", () =>
  withPage(async (page) => {
    await page.waitForFunction(() => window.__ws && window.__ws.readyState === 1);
    await page.evaluate(() => window.__ws.emit({ type: "car", connected: true }));
    await page.click("#gearD");
    const pad = await page.locator("#pad").boundingBox();
    await page.mouse.move(pad.x + pad.width / 2, pad.y + pad.height * 0.2);
    await page.mouse.down();
    await page.waitForTimeout(300);
    await page.mouse.up();
    const drives = await page.evaluate(() => window.__sent.filter((m) => m.op === "drive"));
    assert.ok(drives.length >= 5, `sent while pressed: ${drives.length}`);
    assert.ok(drives.some((m) => m.throttle > 0.1), "upper part of the pad means forward");
    assert.ok(drives.every((m) => m.gear === "D"), "every drive command carries the selected gear");
    assert.equal(drives.at(-1).throttle, 0, "letting go sends throttle 0");
    const count = drives.length;
    await page.waitForTimeout(300);
    const after = await page.evaluate(() => window.__sent.filter((m) => m.op === "drive").length);
    assert.equal(after, count, "nothing is sent after letting go");
  }));

test("the gear starts in N, goes back to N on E-Stop, and shows a change that waits", () =>
  withPage(async (page) => {
    await page.waitForFunction(() => window.__ws && window.__ws.readyState === 1);
    await page.evaluate(() => window.__ws.emit({ type: "car", connected: true }));
    assert.equal(await page.getAttribute("#gearN", "aria-pressed"), "true", "starts in N");
    await page.click("#gearR");
    assert.equal(await page.getAttribute("#gearR", "aria-pressed"), "true");
    let last = await page.evaluate(() => window.__sent.filter((m) => m.op === "drive").at(-1));
    assert.deepEqual([last.gear, last.throttle], ["R", 0], "selecting a gear sends it without driving");
    assert.match(await text(page, "#padHint"), /後ろ/);

    // The car still rolls forward in D: the screen says the change waits.
    await page.evaluate(() => window.__ws.emit({ type: "status", active_version: "1.0.0", config_generation: 0, speed_estimate: 0.2, estop: false, updating: false, gear: "R", gear_engaged: "D" }));
    assert.match(await text(page, "#gearState"), /止まるまで D のまま/);
    assert.match(await text(page, "#gearNow"), /R \/ D/);

    await page.click("#estop");
    assert.equal(await page.getAttribute("#gearN", "aria-pressed"), "true", "E-Stop returns to N");
    assert.equal(await page.locator("#gearD").isDisabled(), true, "D and R are off while E-Stop is latched");
    last = await page.evaluate(() => window.__sent.filter((m) => m.op === "drive").at(-1));
    assert.deepEqual([last.estop, last.gear], [true, "N"]);
    await page.click("#release");
    assert.equal(await page.locator("#gearR").isDisabled(), false);
    assert.equal(await page.getAttribute("#gearN", "aria-pressed"), "true", "still N after the release: select again");
  }));

test("an update request and the car's progress show on the timeline", () =>
  withPage(async (page) => {
    await page.waitForFunction(() => window.__ws && window.__ws.readyState === 1);
    await page.evaluate(() => {
      window.__ws.emit({ type: "car", connected: true });
      window.__ws.emit({ type: "status", active_version: "1.4.0", trial_version: null, driving: false, speed_estimate: 0, estop: false, config_generation: 0, updating: false });
    });
    await page.click("#fw11");
    assert.deepEqual(await page.evaluate(() => window.__sent.filter((m) => m.op === "install")), [{ op: "install", variant: "1.1" }]);
    await page.evaluate(() => {
      window.__ws.emit({ type: "queue", busy: true });
      window.__ws.emit({ type: "progress", step: "trial", detail: "1.5.0 を試験起動中" });
    });
    assert.match(await text(page, "#timeline"), /試験起動/);
    assert.equal(await page.locator("#fw10").isDisabled(), true, "one update at a time");
    await page.evaluate(() => window.__ws.emit({ type: "progress", step: "committed", detail: "1.5.0 に確定" }));
    assert.match(await text(page, "#timeline"), /確定/);
    assert.match(await text(page, "#activeVersion"), /1\.4\.0/);
  }));

test("an out-of-range steering limit is stopped before it is sent", () =>
  withPage(async (page) => {
    await page.waitForFunction(() => window.__ws && window.__ws.readyState === 1 && window.__wasmReady === true, null, { timeout: 10_000 });
    await page.evaluate(() => window.__ws.emit({ type: "car", connected: true }));
    await page.fill("#steerDeg", "80");
    await page.dispatchEvent("#steerDeg", "input");
    assert.equal(await page.locator("#sendConfig").isDisabled(), true);
    assert.match(await text(page, "#configMsg"), /範囲外/);
    await page.fill("#steerDeg", "17");
    await page.dispatchEvent("#steerDeg", "input");
    assert.match(await text(page, "#configMsg"), /最小回転半径/);
    await page.click("#sendConfig");
    const sent = await page.evaluate(() => window.__sent.filter((m) => m.op === "config"));
    assert.equal(sent.length, 1);
    assert.ok(Math.abs(sent[0].max_steer_angle_rad - 17 * Math.PI / 180) < 1e-6);
  }));

test("the drive power limit shows the car's ceiling and is not sent above it", () =>
  withPage(async (page) => {
    await page.waitForFunction(() => window.__ws && window.__ws.readyState === 1);
    await page.evaluate(() => {
      window.__ws.emit({ type: "car", connected: true });
      window.__ws.emit({ type: "status", active_version: "1.0.0", config_generation: 0, speed_estimate: 0, estop: false,
        updating: false, max_forward_power: 0.3, max_forward_power_ceiling: 0.6 });
    });
    await page.waitForFunction(() => document.getElementById("powerCeiling").textContent === "0.60");
    assert.equal(await text(page, "#powerNow"), "0.30");

    await page.fill("#powerLimit", "0.9");
    await page.locator("#powerLimit").dispatchEvent("input");
    assert.match(await text(page, "#powerMsg"), /天井 0\.60/);
    assert.equal(await page.locator("#sendPower").isDisabled(), true, "above the ceiling cannot be sent");

    await page.fill("#powerLimit", "0.45");
    await page.locator("#powerLimit").dispatchEvent("input");
    await page.click("#sendPower");
    const sent = await page.evaluate(() => window.__sent.filter((m) => m.op === "power"));
    assert.deepEqual(sent, [{ op: "power", max_forward_power: 0.45 }]);
  }));

test("the calibration shows the car's values, nudges the centre and is checked before sending", () =>
  withPage(async (page) => {
    await page.waitForFunction(() => window.__ws && window.__ws.readyState === 1);
    const status = (calibration) => page.evaluate((calibration) => {
      window.__ws.emit({ type: "status", active_version: "1.0.0", config_generation: 0, speed_estimate: 0, estop: false,
        updating: false, max_forward_power: 0.3, max_forward_power_ceiling: 0.6, calibration });
    }, calibration);
    await page.evaluate(() => window.__ws.emit({ type: "car", connected: true }));
    assert.equal(await page.locator("#sendCalibration").isDisabled(), true, "nothing to send before the car reports it");
    await status({ steering_center_degrees: 2, max_steering_servo_degrees: 25, steering_direction: 1,
      left_forward_high: false, right_forward_high: true });
    await page.waitForFunction(() => document.getElementById("calNow").textContent === "2°");
    assert.equal(await page.inputValue("#calCenter"), "2");
    assert.equal(await page.inputValue("#calLeftHigh"), "false");
    assert.equal(await text(page, "#calMotorNow"), "Low・High");

    await page.click("#calMinus");
    let sent = await page.evaluate(() => window.__sent.filter((m) => m.op === "calibration"));
    assert.deepEqual(sent, [{ op: "calibration", steering_center_degrees: 1, max_steering_servo_degrees: 25,
      steering_direction: 1, left_forward_high: false, right_forward_high: true }]);

    // an edited form is not overwritten by the next status
    await status({ steering_center_degrees: 2, max_steering_servo_degrees: 25, steering_direction: 1,
      left_forward_high: false, right_forward_high: true });
    assert.equal(await page.inputValue("#calCenter"), "1");

    await page.fill("#calSwing", "90");
    await page.locator("#calSwing").dispatchEvent("input");
    assert.match(await text(page, "#calMsg"), /90°/);
    await page.click("#sendCalibration");
    sent = await page.evaluate(() => window.__sent.filter((m) => m.op === "calibration"));
    assert.equal(sent.length, 1, "out of range is not sent");
  }));

test("the key fingerprints of the PC and the car are compared, and dummy keys are named (#232)", () =>
  withPage(async (page) => {
    await page.waitForFunction(() => window.__ws && window.__ws.readyState === 1);
    const dummy = { mac: "aaaa0001", config_public: "bbbb0002", fota_trusted: ["bbbb0002"] };
    await page.evaluate((dummy) => {
      window.__ws.emit({ type: "car", connected: true });
      window.__ws.emit({ type: "keys", server: { mac: "11111111", config_public: "22222222", fota_trusted: ["22222222"] }, dummy });
      window.__ws.emit({ type: "status", active_version: "1.0.0", trial_version: null, driving: false, speed_estimate: 0, estop: false, config_generation: 0, updating: false,
        keys: { mac: "99999999", config_public: "22222222", fota_trusted: ["33333333", "22222222"] } });
    }, dummy);
    assert.match(await text(page, "#keyMacOk"), /違う/);
    assert.match(await text(page, "#keyConfigOk"), /同じ/);
    assert.match(await text(page, "#keyFotaOk"), /同じ/, "any trusted key that matches the PC's is enough");
    assert.match(await text(page, "#keyMsg"), /--dummy-keys/);

    await page.evaluate((dummy) => {
      window.__ws.emit({ type: "keys", server: dummy, dummy });
      window.__ws.emit({ type: "status", active_version: "1.0.0", trial_version: null, driving: false, speed_estimate: 0, estop: false, config_generation: 0, updating: false, keys: dummy });
    }, dummy);
    assert.match(await text(page, "#keyMacOk"), /同じ/);
    assert.match(await text(page, "#keyMacCar"), /ダミー/);
    assert.match(await text(page, "#keyMsg"), /台の上/);
  }));

test("the car's diagnostics show why it does not drive (#233)", () =>
  withPage(async (page) => {
    await page.waitForFunction(() => window.__ws && window.__ws.readyState === 1);
    const base = { type: "status", active_version: "1.0.0", trial_version: null, driving: false, speed_estimate: 0, estop: false, config_generation: 0, updating: false };
    await page.evaluate((base) => {
      window.__ws.emit({ type: "car", connected: true });
      window.__ws.emit({ ...base, diagnostics: {
        launcher: "activating", launcher_restarts: 17,
        launcher_log: ["sdv-picarx: cannot bind vehicle health socket: Permission denied (os error 13)"],
        vehicle_ready: false, data_volume: null, socket_dir_owner: "root", socket_dir_entries: [] } });
    }, base);
    assert.match(await text(page, "#diagLauncher"), /activating（再起動 17 回）/);
    assert.match(await text(page, "#diagVehicle"), /応答なし/);
    assert.match(await text(page, "#diagVolume"), /マウントされていません/);
    assert.match(await text(page, "#diagSockets"), /持ち主 root/);
    assert.match(await text(page, "#diagMsg"), /sdv-app のはず/);
    assert.match(await text(page, "#diagLog"), /Permission denied/);
    assert.equal(await page.locator("#diagLog").isVisible(), true, "the log shows while something is wrong");

    await page.evaluate((base) => window.__ws.emit({ ...base, diagnostics: {
      launcher: "active", launcher_restarts: 0, launcher_log: ["old line"], vehicle_ready: true,
      data_volume: "/dev/loop0", socket_dir_owner: "sdv-app", socket_dir_entries: ["health.sock", "input.sock", "workers"] } }), base);
    assert.match(await text(page, "#diagLauncher"), /^active$/);
    assert.match(await text(page, "#diagSockets"), /health\.sock・input\.sock/);
    assert.equal(await text(page, "#diagMsg"), "");
    assert.equal(await page.locator("#diagLog").isVisible(), false, "no log while all is well");
  }));
