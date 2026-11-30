// Smoke tests for the browser GUI. Only what needs a real browser: the logic is covered by tests/integration.
import { test, before, after } from "node:test";
import assert from "node:assert/strict";
import { startServer, launchBrowser, openPage, text, setSpeed, startTwin } from "./helpers.mjs";

let server, browser;
before(async () => { server = await startServer(); browser = await launchBrowser(); });
after(async () => { await browser?.close(); await server?.close(); });

async function withPage(path, fn) {
  const s = await openPage(browser, server.url + path);
  try { await fn(s); assert.deepEqual(s.errors, [], "no console or page errors"); } finally { await s.close(); }
}

test("the simulator starts: the wasm loads and time advances", () =>
  withPage("", async ({ page }) => {
    await page.waitForFunction(() => parseFloat(document.getElementById("s_t").textContent) > 0.3, null, { timeout: 10_000 });
    assert.equal(await page.locator("#err").isVisible(), false, "no load error banner");
  }));

test("config: a valid config is saved, an invalid one is rejected with the reason, and the previous one comes back", () =>
  withPage("", async ({ page }) => {
    await page.click("#cfgbox summary");
    await page.uncheck("#trialOn"); // this test is about saving, not about the trial
    const set = async (id, value) => { await page.fill(id, String(value)); await page.dispatchEvent(id, "input"); };

    await set("#f_tuning_safety_heartbeat_timeout_ms", 300);
    await page.click("#cfgSave");
    assert.match(await text(page, "#nvmStatus"), /Active: 正常 \(seq 1\)/);

    await set("#f_vehicle_spec_max_accel_mps2", 99);
    await page.click("#cfgSave");
    const rejected = await text(page, "#cfgMsg");
    assert.match(rejected, /拒否しました/);
    assert.match(rejected, /vehicle_spec\.max_accel_mps2/, "the reason names the field");
    assert.match(await text(page, "#nvmStatus"), /Active: 正常 \(seq 1\)/, "nothing was stored");

    await set("#f_vehicle_spec_max_accel_mps2", 3);
    await page.click("#cfgSave");
    assert.match(await text(page, "#nvmStatus"), /Active: 正常 \(seq 2\)/);

    await page.click("#cfgRollback");
    assert.equal(await page.inputValue("#f_vehicle_spec_max_accel_mps2"), "2", "back to the default acceleration");
    assert.equal(await page.inputValue("#f_tuning_safety_heartbeat_timeout_ms"), "300", "the first config is the one that came back");
  }));

test("fault injection: two stopped ECUs end in an E-STOP and the car stops", () =>
  withPage("", async ({ page }) => {
    await page.click("#scnbox summary");
    await page.click('.scnpreset[data-p="fault"]');
    await page.click("#scnPlay");
    await setSpeed(page, 4);
    await page.waitForFunction(() => document.getElementById("safety").className.includes("estop"), null, { timeout: 20_000 });
    await page.waitForFunction(() => parseFloat(document.getElementById("s_v").textContent) === 0, null, { timeout: 20_000 });
  }));

test("steering sign: left makes the yaw rate positive, right negative", () =>
  withPage("", async ({ page }) => {
    for (const [key, sign] of [["ArrowLeft", 1], ["ArrowRight", -1]]) {
      await page.reload();
      await page.keyboard.down("ArrowUp");
      await page.waitForFunction(() => parseFloat(document.getElementById("s_v").textContent) > 1.0, null, { timeout: 15_000 });
      await page.keyboard.down(key);
      await page.waitForFunction((s) => parseFloat(document.getElementById("s_yr").textContent) * s > 5, sign, { timeout: 10_000 });
      await page.keyboard.up(key);
      await page.keyboard.up("ArrowUp");
    }
  }));

test("config trial: a watchdog that is too strict is rolled back by itself after a short bus outage", () =>
  withPage("", async ({ page }) => {
    await page.click("#cfgbox summary");
    await page.fill("#f_tuning_safety_heartbeat_timeout_ms", "200");
    await page.dispatchEvent("#f_tuning_safety_heartbeat_timeout_ms", "input");
    await page.click("#cfgSave");
    await page.waitForSelector("#trialStatus.running");
    await page.click("#bdown"); // bus down: with 200 ms this looks like dead ECUs; the default 1000 ms would ignore it
    await page.waitForTimeout(800);
    await page.click("#bdown");
    await page.waitForSelector("#trialStatus.failed", { timeout: 10_000 });
    assert.match(await text(page, "#cfgMsg"), /自動で元の設定に戻しました/);
    assert.equal(await page.inputValue("#f_tuning_safety_heartbeat_timeout_ms"), "1000", "the factory defaults run again");
  }));

test("FOTA demo: drive, update while parked, drive the same course again", () =>
  withPage("fota-demo.html", async ({ page }) => {
    await page.click("#driveBefore");
    await page.waitForSelector("#runUpdate:not([disabled])", { timeout: 60_000 });
    assert.match(await text(page, "#driveState"), /停車中/);
    await page.click("#runUpdate");
    await page.waitForSelector("#driveAfter:not([disabled])", { timeout: 60_000 });
    assert.match(await text(page, "#status"), /更新成功/);
    assert.match(await text(page, "#activeSummary"), /active slot: B/);
    await page.click("#driveAfter");
    await page.waitForFunction(() => /最大軌跡差/.test(document.getElementById("routeDelta").textContent), null, { timeout: 60_000 });
  }));

test("twin panel: connects to sdv-twin (Pi side), shows its live state, and disconnects", async () => {
  const twin = await startTwin();
  try {
    await withPage("", async ({ page }) => {
      await page.locator("#twinbox summary").click();
      // the address field keeps keys to itself: typing Space there must not toggle the simulator's E-STOP
      await page.focus("#twinUrl");
      await page.keyboard.press("Space");
      assert.equal(await page.locator("#estop").getAttribute("aria-pressed"), "false");
      await page.fill("#twinUrl", twin.url);
      await page.click("#twinConnect");
      await page.waitForFunction(() => /受信中/.test(document.getElementById("twinStatus").textContent), null, { timeout: 10_000 });
      assert.match(await text(page, "#twinInfo"), /Pi の上のシミュレーション/);
      const t0 = parseFloat(await text(page, "#tw_t"));
      await page.waitForFunction((t) => parseFloat(document.getElementById("tw_t").textContent) > t + 0.3, t0, { timeout: 10_000 });
      assert.match(await text(page, "#tw_safety"), /NORMAL/);
      await page.click("#twinDisconnect");
      await page.waitForFunction(() => /切断しました/.test(document.getElementById("twinStatus").textContent));
      assert.equal(await page.locator("#twinConnect").isEnabled(), true);
    });
  } finally { await twin.close(); }
});
