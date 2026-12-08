"use strict";
// 実機（Pi）の欄（デジタルツイン。段階 A #193: 見る、段階 B-2 #204: 操作して比べる。ADR-0006）。
// Pi の sdv-twin に WebSocket でつなぐ。鍵を入れて「操作を取る」と、この画面のシミュレーションと
// 同じ入力を Pi に送り、両方の位置のずれと遅れを表示する。形式は rust/sdv-twin/README.md。
(() => {
  const PROTO = 1;                 // この画面が分かる sdv-twin の形式の版
  const STALE_MS = 2000;           // これより長く受信が無ければ「途絶」と表示する
  const SEND_EVERY_STEPS = 2;      // 操作中は 2 周期（20 ms）ごとに今の入力を送る（デッドマン 200 ms）
  const DEFAULT_URL = "ws://sdv-pi.local:8765/";
  const URL_KEY = "sdv.twin.url", SECRET_KEY = "sdv.twin.key";
  const DATA_ID = { claim: 0x5401, drive: 0x5402, release: 0x5403 };
  const SAFETY = { normal: "NORMAL（正常）", degraded: "DEGRADED（縮退運転）", estop: "E-STOP（非常停止）" };
  const el = (id) => document.getElementById(id);
  const deg = (rad) => (rad * 180 / Math.PI).toFixed(1);

  // ---------- MAC（sdv-sec の frame_mac と同じ計算。WebCrypto は localhost / https でだけ使える）----------
  const hexToBytes = (hex) => new Uint8Array(hex.match(/../g).map((h) => parseInt(h, 16)));
  const bytesToHex = (bytes) => Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
  const hmacKey = (raw) => crypto.subtle.importKey("raw", raw, { name: "HMAC", hash: "SHA-256" }, false, ["sign"]);
  const crypt = {
    /** session_key = HMAC-SHA256(鍵, "sdv-twin/1 control" || nonce) を、HMAC の鍵として返す */
    async sessionKey(keyHex, nonceHex) {
      const label = new TextEncoder().encode("sdv-twin/1 control");
      const nonce = hexToBytes(nonceHex);
      const msg = new Uint8Array(label.length + nonce.length);
      msg.set(label); msg.set(nonce, label.length);
      const raw = new Uint8Array(await crypto.subtle.sign("HMAC", await hmacKey(hexToBytes(keyHex)), msg));
      return { raw, key: await hmacKey(raw) };
    },
    /** 送る値: f32 にそろえ、-0 を +0 にする（JSON は -0 を "0" と書くが、f32 の -0 は符号のビットが
     *  立つので、MAC の対象のバイト列が Pi の読んだ値と食い違う） */
    driveFields({ throttle, brake, steer, estop, gear }) {
      const f32 = (v) => Math.fround(v) + 0;
      const fields = { throttle: f32(throttle), brake: f32(brake), steer: f32(steer), estop: !!estop };
      if (gear !== undefined) fields.gear = gear;
      return fields;
    },
    /** drive の payload: throttle・brake・steer（f32 BE）、estop（u8）。ギア（ADR-0007）を送るときは、
     *  その後ろに 1 バイト（0 N・1 D・2 R）。ギアのない古い形は 13 バイト */
    drivePayload({ throttle, brake, steer, estop, gear }) {
      const withGear = gear !== undefined;
      const p = new DataView(new ArrayBuffer(withGear ? 14 : 13));
      p.setFloat32(0, throttle); p.setFloat32(4, brake); p.setFloat32(8, steer); p.setUint8(12, estop ? 1 : 0);
      if (withGear) p.setUint8(13, { N: 0, D: 1, R: 2 }[gear]);
      return new Uint8Array(p.buffer);
    },
    /** tag = HMAC-SHA256(session_key, data_id (u16 BE) || seq (u32 BE) || payload) の先頭 8 バイト（16 進） */
    async tag(session, dataId, seq, payload) {
      const msg = new DataView(new ArrayBuffer(6 + payload.length));
      msg.setUint16(0, dataId); msg.setUint32(2, seq);
      new Uint8Array(msg.buffer).set(payload, 6);
      return bytesToHex(new Uint8Array(await crypto.subtle.sign("HMAC", session.key, msg.buffer)).slice(0, 8));
    },
  };
  window.sdvTwinCrypto = { ...crypt, bytesToHex }; // E2E で既知の値と突き合わせるため

  const box = el("twinbox");
  if (!box) return;
  const url = el("twinUrl"), connectBtn = el("twinConnect"), disconnectBtn = el("twinDisconnect");
  const status = el("twinStatus"), info = el("twinInfo");
  const keyInput = el("twinKey"), remember = el("twinRemember");
  const claimBtn = el("twinClaim"), releaseBtn = el("twinRelease"), ctl = el("twinCtl");

  let ws = null, hello = null, lastAt = 0, frames = [], lastSeq = 0, missed = 0, closedByUser = false;
  // 操作
  let session = null, seq = 0, sendChain = Promise.resolve(), driving = false, steps = 0, badTags = 0;
  const sentAt = new Map();         // 送った drive の seq → 送った時刻
  // 比較
  let pcByTick = new Map(), pcTick = 0, piPending = [], pcTrail = [], piTrail = [], diff = null, latencies = [];

  try { url.value = localStorage.getItem(URL_KEY) || DEFAULT_URL; } catch { url.value = DEFAULT_URL; }
  try {
    const saved = localStorage.getItem(SECRET_KEY);
    keyInput.value = saved || sessionStorage.getItem(SECRET_KEY) || "";
    remember.checked = !!saved;
  } catch { /* 保存場所が使えなくても、その場で入れれば動く */ }

  function setStatus(text, cls) { status.textContent = text; status.className = "msg" + (cls ? " " + cls : ""); }
  function setCtl(text, cls) { ctl.textContent = text; ctl.className = "msg" + (cls ? " " + cls : ""); }

  // https のページから家の Pi（暗号化なしの ws://）へは、ブラウザがつながせない（混在コンテンツ）。
  if (location.protocol === "https:") el("twinHttps").hidden = false;

  function keyHex() {
    const k = keyInput.value.trim().toLowerCase();
    return /^[0-9a-f]{64}$/.test(k) ? k : null;
  }
  function saveKey() {
    const k = keyInput.value.trim();
    try {
      if (remember.checked) { localStorage.setItem(SECRET_KEY, k); sessionStorage.removeItem(SECRET_KEY); }
      else { sessionStorage.setItem(SECRET_KEY, k); localStorage.removeItem(SECRET_KEY); }
    } catch { /* 覚えられなくても、この場の操作はできる */ }
  }

  function updateButtons() {
    const canDrive = !!(ws && hello && hello.control);
    claimBtn.disabled = !canDrive || driving;
    releaseBtn.disabled = !driving;
    el("twinCtlBox").hidden = !canDrive;
  }

  function setConnected(on) {
    connectBtn.disabled = on; disconnectBtn.disabled = !on; url.disabled = on;
    updateButtons();
  }

  // ---------- 送る（seq の順に送るため、MAC の計算をつなげる）----------
  function sendSigned(type, payload, fields) {
    if (!ws || !session) return;
    const n = ++seq;
    const sock = ws, s = session;
    sendChain = sendChain.then(async () => {
      const tag = await crypt.tag(s, DATA_ID[type], n, payload);
      if (sock.readyState === WebSocket.OPEN) {
        if (type === "drive") sentAt.set(n, performance.now());
        sock.send(JSON.stringify({ type, seq: n, ...fields, tag }));
      }
    }).catch(() => { /* 送れなければ送らない（Pi はデッドマンで止まる） */ });
  }

  function sendDrive() {
    const inp = window.sdvSim.input();
    const fields = crypt.driveFields(inp);
    sendSigned("drive", crypt.drivePayload(fields), fields);
  }

  // ---------- 操作を取る・離す ----------
  async function claim() {
    const k = keyHex();
    if (!k) { setCtl("鍵は 16 進 64 文字です（Pi の --control-key のファイルの中身）", "err"); return; }
    if (!window.crypto?.subtle) { setCtl("この画面ではブラウザの暗号機能が使えません。http://localhost で開いてください（https か localhost でだけ使える）", "err"); return; }
    saveKey();
    try { session = await crypt.sessionKey(k, hello.control.nonce); } catch (e) { setCtl("鍵を使えません: " + e.message, "err"); return; }
    sendSigned("claim", new Uint8Array(0), {});
    setCtl("操作を取っています…");
  }

  function startDriving() {
    driving = true; steps = 0; badTags = 0;
    pcByTick = new Map(); pcTick = 0; piPending = []; pcTrail = []; piTrail = []; latencies = []; sentAt.clear();
    diff = { cur: 0, max: 0, sum: 0, n: 0 };
    window.sdvSim.startTwin();          // Pi と同じ初期状態から（Pi も claim でリセットされた）
    window.sdvSim.lock(true);
    el("twinCfgWarn").hidden = window.sdvSim.usesDefaultConfig();
    window.sdvSim.onStep((o) => {
      const s = window.sdvSim.state(o);
      pcTick = Math.round(s.t * 100);
      pcByTick.set(pcTick, s);
      settle();
      if (pcTrail.length === 0 || Math.hypot(s.x - pcTrail[pcTrail.length - 1].x, s.y - pcTrail[pcTrail.length - 1].y) > 0.02) pcTrail.push(s);
      // 最初の周期ですぐ送る: Pi は最初の操作が届くまで時刻を止めて待つ（時刻合わせ）
      if (steps++ % SEND_EVERY_STEPS === 0) sendDrive();
    });
    setCtl("操作中: この画面の入力を Pi に送っています（タブを隠すと離します）", "ok");
    updateButtons();
  }

  function stopDriving(message, cls) {
    if (driving) { window.sdvSim.onStep(null); window.sdvSim.lock(false); }
    driving = false;
    if (message) setCtl(message, cls);
    updateButtons();
  }

  function release(message) {
    if (driving) sendSigned("release", new Uint8Array(0), {});
    stopDriving(message ?? "操作を離しました");
  }

  // 送り続けられない状況では離す（送らなければ Pi はデッドマンで止まるが、こちらから先に離す）
  document.addEventListener("visibilitychange", () => { if (document.hidden && driving) release("タブが隠れたので、操作を離しました"); });
  addEventListener("blur", () => { if (driving) release("ウィンドウからフォーカスが外れたので、操作を離しました"); });

  // ---------- 受け取る ----------
  function show(f) {
    el("tw_t").textContent = f.t.toFixed(2);
    el("tw_v").textContent = f.state.v.toFixed(2);
    el("tw_x").textContent = f.state.x.toFixed(2);
    el("tw_y").textContent = f.state.y.toFixed(2);
    el("tw_yaw").textContent = deg(f.state.yaw);
    el("tw_sc").textContent = deg(f.cmd.steer_angle);
    el("tw_in").textContent = `${f.input.throttle.toFixed(2)} / ${f.input.brake.toFixed(2)} / ${f.input.steer.toFixed(2)}${f.input.gear ? ` / ${f.input.gear}` : ""}`;
    const safety = SAFETY[f.safety.system_state] ?? f.safety.system_state;
    el("tw_safety").textContent = f.safety.estop ? `${safety}・E-STOP 要求あり` : safety;
    el("tw_safety").dataset.state = f.safety.system_state;
    // 車両アプリ（--source vehicle）から来たときだけ: 出力を書けたか、入力側の E-STOP 要求
    const host = el("tw_host");
    host.parentElement.hidden = !f.host;
    if (f.host) {
      host.textContent = (f.host.apply_ok ? "出力 OK" : "出力の書き込み失敗") + (f.host.estop_input ? "・入力の E-STOP 要求あり" : "");
      host.className = f.host.apply_ok ? "" : "bad";
    }
  }

  /** 同じ時刻（操作を取ってからの時間）の、この画面と Pi の位置の距離 */
  function compare(f) {
    if (!driving || !f.control) return;
    const sent = sentAt.get(f.control.seq);
    if (sent !== undefined) {
      latencies.push(performance.now() - sent);
      if (latencies.length > 100) latencies.shift();
      for (const k of sentAt.keys()) { if (k <= f.control.seq) sentAt.delete(k); else break; }
    }
    piTrail.push({ x: f.state.x, y: f.state.y });
    // Pi は claim を受けた時点でリセットし、この画面は返事を受けてからリセットするので、Pi の時刻の
    // ほうが少し先を行く。その時刻にこの画面が追いついたときに比べる。
    piPending.push({ tick: Math.round(f.t * 100), x: f.state.x, y: f.state.y });
    if (piPending.length > 400) piPending.shift();
    settle();
  }

  /** この画面が追いついた Pi の時刻について、ずれを数える */
  function settle() {
    while (piPending.length) {
      const p = piPending[0];
      const pc = pcByTick.get(p.tick);
      if (!pc) {
        if (p.tick < pcTick - 300) { piPending.shift(); continue; } // とうに過ぎた（記録が無い）: 捨てる
        return; // まだその時刻まで進んでいない
      }
      piPending.shift();
      const d = Math.hypot(pc.x - p.x, pc.y - p.y);
      diff.cur = d; diff.max = Math.max(diff.max, d); diff.sum += d; diff.n += 1;
    }
    for (const k of pcByTick.keys()) { if (k < pcTick - 3000) pcByTick.delete(k); else break; }
  }

  function showComparison() {
    if (!diff) return;
    el("tw_div").textContent = diff.n ? `${diff.cur.toFixed(3)} m（最大 ${diff.max.toFixed(3)}・平均 ${(diff.sum / diff.n).toFixed(3)}）` : "-";
    const sorted = [...latencies].sort((a, b) => a - b);
    el("tw_lat").textContent = sorted.length ? `${sorted[Math.floor(sorted.length / 2)].toFixed(0)} ms（中央値。Pi の送信周期の分を含む）` : "-";
    drawTrails();
  }

  function drawTrails() {
    const c = el("twinMap"), g = c.getContext("2d");
    const w = c.clientWidth, h = c.clientHeight, dpr = devicePixelRatio || 1;
    if (c.width !== w * dpr) { c.width = w * dpr; c.height = h * dpr; }
    g.setTransform(dpr, 0, 0, dpr, 0, 0); g.clearRect(0, 0, w, h);
    const pts = pcTrail.concat(piTrail);
    if (pts.length < 2) return;
    const xs = pts.map((p) => p.x), ys = pts.map((p) => p.y);
    const minX = Math.min(...xs), maxX = Math.max(...xs), minY = Math.min(...ys), maxY = Math.max(...ys);
    const scale = Math.min((w - 16) / Math.max(maxX - minX, 0.5), (h - 16) / Math.max(maxY - minY, 0.5));
    const px = (p) => [8 + (p.x - minX) * scale, h - 8 - (p.y - minY) * scale];
    const css = getComputedStyle(document.documentElement);
    for (const [trail, color, width] of [[pcTrail, css.getPropertyValue("--accent"), 3], [piTrail, css.getPropertyValue("--warn"), 1.5]]) {
      g.strokeStyle = color.trim(); g.lineWidth = width; g.beginPath();
      trail.forEach((p, i) => { const [x, y] = px(p); if (i) g.lineTo(x, y); else g.moveTo(x, y); });
      g.stroke();
    }
  }

  function onMessage(ev) {
    let m;
    try { m = JSON.parse(ev.data); } catch { return; }
    if (m.type === "hello") {
      if (m.proto !== PROTO) {
        // 画面と Pi のソフトの版が違う（どちらかだけ更新した）。読み違えるより止める。
        closedByUser = true;
        ws.close();
        setStatus(`形式の版が合いません（Pi: ${m.proto}、この画面: ${PROTO}）。画面か Pi のソフトを同じ版にそろえてください。`, "err");
        return;
      }
      hello = m;
      const SOURCES = { sim: "Pi の上のシミュレーション", vehicle: "車両アプリ（実機に出した指令）" };
      info.textContent = `出どころ: ${SOURCES[m.source] ?? m.source}、${m.software}、${m.rate_hz} 回/秒、${m.control ? "鍵を知っている画面は操作できる" : "読み取り専用"}`;
      setStatus("接続済み（受信待ち）", "ok");
      setCtl(m.control ? "操作するには、鍵を入れて「操作を取る」" : "");
      updateButtons();
      return;
    }
    if (!hello) return;
    if (m.type === "control_status") {
      if (m.holder === "you" && !driving) startDriving();
      else if (m.holder !== "you" && driving) stopDriving(m.reason === "released" ? "操作を離しました" : "操作が切れました（Pi に 200 ms 届かなかった、など）。止まっています", m.reason === "released" ? "" : "err");
      else if (m.reason === "busy") setCtl("ほかの画面が操作中です", "err");
      else if (m.holder === "other" && !driving) setCtl("ほかの画面が操作中です");
      return;
    }
    if (m.type === "control_error") {
      if (m.reason === "bad_tag") { badTags += 1; setCtl(`Pi が受け付けませんでした（鍵が違う可能性: ${badTags} 回）`, "err"); }
      return;
    }
    if (m.type !== "state") return;
    const now = performance.now();
    if (lastSeq && m.seq > lastSeq + 1) missed += m.seq - lastSeq - 1;
    lastSeq = m.seq;
    lastAt = now;
    frames.push(now);
    show(m);
    compare(m);
  }

  function tick() {
    if (!ws || !hello) return;
    const now = performance.now();
    frames = frames.filter((t) => now - t < 1000);
    el("tw_rate").textContent = `${frames.length} 回/秒` + (missed ? `（取りこぼし ${missed}）` : "");
    if (lastAt && now - lastAt > STALE_MS) setStatus(`途絶: ${((now - lastAt) / 1000).toFixed(1)} 秒受信なし（表示は最後に受け取った値）`, "err");
    else if (lastAt) setStatus("接続済み・受信中", "ok");
    showComparison();
  }
  setInterval(tick, 250);

  function connect() {
    const target = url.value.trim();
    if (!/^wss?:\/\//.test(target)) { setStatus("アドレスは ws:// で始めてください（例: " + DEFAULT_URL + "）", "err"); return; }
    try { localStorage.setItem(URL_KEY, target); } catch { /* 保存できなくても接続はする */ }
    hello = null; lastAt = 0; frames = []; lastSeq = 0; missed = 0; closedByUser = false;
    session = null; seq = 0; sendChain = Promise.resolve();
    info.textContent = ""; setCtl("");
    setStatus("接続中…");
    try { ws = new WebSocket(target); } catch (e) { setStatus("接続できません: " + e.message, "err"); return; }
    setConnected(true);
    ws.onmessage = onMessage;
    ws.onerror = () => { /* 理由は onclose で出す（ブラウザは詳細を教えない） */ };
    ws.onclose = (ev) => {
      const wasOpen = hello !== null;
      ws = null; hello = null;
      stopDriving(driving ? "接続が切れたので、操作は終わりました（Pi はデッドマンで止まります）" : null, "err");
      setConnected(false);
      if (closedByUser) { if (!status.classList.contains("err")) setStatus("切断しました"); return; }
      if (ev.code === 1013) setStatus("Pi 側の接続数の上限です。ほかの画面を閉じてから再接続してください。", "err");
      else if (ev.code === 1008) setStatus("鍵が違うため、Pi が接続を切りました。鍵を確かめてください。", "err");
      else if (wasOpen) setStatus(`切断されました（${ev.code}${ev.reason ? "・" + ev.reason : ""}）`, "err");
      else setStatus("つながりませんでした。Pi で sdv-twin が --listen 0.0.0.0:8765 で動いているか、アドレス（ホスト名・ポート）が合っているか確かめてください。", "err");
    };
  }

  connectBtn.addEventListener("click", connect);
  disconnectBtn.addEventListener("click", () => { if (ws) { if (driving) release(); closedByUser = true; ws.close(); } });
  claimBtn.addEventListener("click", claim);
  releaseBtn.addEventListener("click", () => release());
  remember.addEventListener("change", saveKey);
  // 入力欄のキーは画面全体の操作（Space で E-STOP、矢印でステア）に渡さず、入力欄の中だけで使う。
  for (const input of [url, keyInput]) {
    input.addEventListener("keydown", (e) => {
      e.stopPropagation();
      if (e.key === "Enter") (input === url ? connect() : claim());
    });
  }
  updateButtons();
})();
