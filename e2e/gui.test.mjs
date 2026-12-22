// Smoke tests for the browser GUI. Only what needs a real browser: the logic is covered by tests/integration.
import { test, before, after } from "node:test";
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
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

test("gear R: the simulator reverses, and D <-> R waits for a standstill", () =>
  withPage("", async ({ page }) => {
    await page.click("#gearR");
    assert.equal(await page.getAttribute("#gearR", "aria-pressed"), "true");
    await page.keyboard.down("ArrowUp");
    await page.waitForFunction(() => parseFloat(document.getElementById("s_v").textContent) < -0.5, null, { timeout: 15_000 });
    // D while rolling backwards: R stays engaged until the car has stopped
    await page.click("#gearD");
    await page.waitForFunction(() => /R（D は停止後）/.test(document.getElementById("gearO").textContent), null, { timeout: 5_000 });
    await page.keyboard.up("ArrowUp");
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

// The page shows what sdv_core.wasm decides (the same packages as tests/integration), so only the path
// through the page is tested here.
/** Press the update button and wait until the log has gone on and ends with `event`. */
async function update(page, event) {
  const before = await page.locator("#eventLog li").count();
  await page.click("#runUpdate");
  await logEndsWith(page, event, before);
}
const logEndsWith = (page, event, before = 0) => page.waitForFunction(([e, n]) => {
  const log = document.getElementById("eventLog").children;
  return log.length > n && log[log.length - 1].dataset.event === e;
}, [event, before], { timeout: 30_000 });
const choose = (page, name) => page.check(`input[name="package"][value="${name}"]`);

test("FOTA demo: refused while driving, updated while parked, and the same course is driven differently", () =>
  withPage("fota-demo.html", async ({ page }) => {
    await page.waitForSelector("#drive:not([disabled])");
    await page.selectOption("#speed", "8");
    await page.click("#drive");
    await page.waitForFunction(() => parseFloat(document.getElementById("driveSpeed").textContent) > 1);
    await update(page, "refused");
    assert.match(await text(page, "#status"), /NOT_STOPPED/);
    await page.waitForSelector("#drive:not([disabled])", { timeout: 30_000 });

    await choose(page, "steering_1_1_0");
    assert.match(await text(page, "#check"), /1\.1\.0/);
    await update(page, "committed");
    assert.match(await text(page, "#activeSummary"), /Slot B.*1\.1\.0/);
    await page.click("#drive");
    await page.waitForFunction(() => /[1-9]\d*\.\d+ m|0\.[1-9]\d* m/.test(document.getElementById("routeDelta").textContent), null, { timeout: 30_000 });
  }));

test("FOTA demo: a tampered package, software that does not start and an E-Stop all leave the old software", () =>
  withPage("fota-demo.html", async ({ page }) => {
    await page.waitForSelector("#runUpdate:not([disabled])");
    await page.selectOption("#speed", "8");
    for (const [name, event, code] of [["bad_hash", "rejected", /HASH_MISMATCH/], ["bad_signature", "rejected", /SIGNATURE_INVALID/], ["no_boot", "rolled_back", /BOOT_FAILED/]]) {
      await choose(page, name);
      await update(page, event);
      assert.match(await text(page, "#status"), code);
      assert.match(await text(page, "#activeSummary"), /Slot A.*1\.0\.0/);
    }
    await page.selectOption("#speed", "1"); // time to press the button
    await choose(page, "steering_1_1_0");
    await update(page, "trial_started");
    await page.click("#estop");
    await logEndsWith(page, "rolled_back");
    assert.match(await text(page, "#driveState"), /E-STOP/);
    assert.match(await text(page, "#activeSummary"), /Slot A.*1\.0\.0/);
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

test("twin MAC: the page computes the same session key and tags as the Python reference vectors", () =>
  withPage("", async ({ page }) => {
    const vectors = JSON.parse(await readFile(new URL("../rust/sdv-twin/tests/vectors/control_mac.json", import.meta.url), "utf8"));
    const got = await page.evaluate(async (v) => {
      const c = window.sdvTwinCrypto;
      const session = await c.sessionKey(v.key, v.nonce);
      const tags = [];
      for (const m of v.messages) {
        const payload = m.type === "drive" ? c.drivePayload(m) : new Uint8Array(0);
        tags.push({ payload: c.bytesToHex(payload), tag: await c.tag(session, m.data_id, m.seq, payload) });
      }
      // a centred slider gives steer -0: it must be sent as +0 (JSON cannot carry the sign of zero)
      const zero = c.bytesToHex(c.drivePayload(c.driveFields({ throttle: 0, brake: 0, steer: -0, estop: false })));
      return { session: c.bytesToHex(session.raw), tags, zero };
    }, vectors);
    assert.equal(got.zero, "00".repeat(13));
    assert.equal(got.session, vectors.session_key);
    assert.deepEqual(got.tags, vectors.messages.map((m) => ({ payload: m.payload, tag: m.tag })));
  }));

test("twin driving: a wrong key is refused; with the key, the PC and Pi simulations follow the same input and stay together", async () => {
  const key = "5a".repeat(32);
  const twin = await startTwin({ controlKey: key });
  try {
    await withPage("", async ({ page }) => {
      await page.locator("#twinbox summary").click();
      await page.fill("#twinUrl", twin.url);
      await page.click("#twinConnect");
      await page.locator("#twinCtlBox").waitFor({ state: "visible" });

      await page.fill("#twinKey", "a5".repeat(32));
      await page.click("#twinClaim");
      await page.waitForFunction(() => /鍵が違う/.test(document.getElementById("twinCtl").textContent));
      assert.equal(await page.locator("#spd").isEnabled(), true, "not driving");

      await page.fill("#twinKey", key);
      await page.click("#twinClaim");
      await page.waitForFunction(() => /操作中/.test(document.getElementById("twinCtl").textContent), null, { timeout: 10_000 });
      assert.equal(await page.locator("#spd").isEnabled(), false, "speed is locked while driving");
      await page.evaluate(() => {
        for (const [id, v] of [["thr", 0.5], ["str", 0.3]]) { const s = document.getElementById(id); s.value = v; s.dispatchEvent(new Event("input")); }
      });
      // Pi follows: frames made from this page's input arrive, and it moves (the display may still show
      // the Pi's demo from before the claim for a moment, so wait for the input first)
      await page.waitForFunction(() => document.getElementById("tw_in").textContent === "0.50 / 0.00 / -0.30 / D", null, { timeout: 10_000 });
      await page.waitForFunction(() => parseFloat(document.getElementById("tw_v").textContent) > 0.5, null, { timeout: 10_000 });
      assert.doesNotMatch(await text(page, "#twinCtl"), /受け付けませんでした/, "every request was accepted");
      await page.waitForTimeout(1500);
      const div = await text(page, "#tw_div");
      const max = parseFloat(/最大 ([\d.]+)/.exec(div)[1]);
      assert.ok(max < 0.3, `the two simulations stay together: ${div}`);
      assert.match(await text(page, "#tw_lat"), /ms/);

      // Reversing (ADR-0007): brake to a stop, select R, and both simulations go backwards together
      const setInput = (values) => page.evaluate((v) => {
        for (const [id, x] of v) { const s = document.getElementById(id); s.value = x; s.dispatchEvent(new Event("input")); }
      }, values);
      await setInput([["thr", 0], ["brk", 1], ["str", 0]]);
      await page.click("#gearR");
      await page.waitForFunction(() => document.getElementById("tw_in").textContent.endsWith("/ R"), null, { timeout: 10_000 });
      await page.waitForFunction(() => Math.abs(parseFloat(document.getElementById("tw_v").textContent)) < 0.02, null, { timeout: 15_000 });
      await setInput([["brk", 0], ["thr", 0.5]]);
      await page.waitForFunction(() => parseFloat(document.getElementById("tw_v").textContent) < -0.3, null, { timeout: 10_000 });
      await page.waitForTimeout(1000);
      const back = await text(page, "#tw_div");
      assert.ok(parseFloat(/最大 ([\d.]+)/.exec(back)[1]) < 0.3, `still together while reversing: ${back}`);
      assert.doesNotMatch(await text(page, "#twinCtl"), /受け付けませんでした/, "requests with a gear are accepted");

      await page.click("#twinRelease");
      await page.waitForFunction(() => /離しました/.test(document.getElementById("twinCtl").textContent));
      assert.equal(await page.locator("#spd").isEnabled(), true, "unlocked after release");
      // Pi stops on its own once nobody drives
      await page.waitForFunction(() => /E-STOP 要求あり/.test(document.getElementById("tw_safety").textContent), null, { timeout: 5_000 });

      // driving again, then the tab is hidden: the page lets go by itself
      await page.click("#twinClaim");
      await page.waitForFunction(() => /操作中/.test(document.getElementById("twinCtl").textContent), null, { timeout: 10_000 });
      await page.evaluate(() => {
        Object.defineProperty(document, "hidden", { value: true, configurable: true });
        document.dispatchEvent(new Event("visibilitychange"));
      });
      await page.waitForFunction(() => /タブが隠れた/.test(document.getElementById("twinCtl").textContent));
      assert.equal(await page.locator("#twinClaim").isEnabled(), true);
    });
  } finally { await twin.close(); }
});
