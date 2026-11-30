"use strict";
// 実機（Pi）の状態を表示する欄（デジタルツイン 段階 A、issue #193）。
// Pi の sdv-twin に WebSocket でつなぎ、受け取るだけ（何も送らない）。形式は rust/sdv-twin/README.md。
(() => {
  const PROTO = 1;                 // この画面が分かる sdv-twin の形式の版
  const STALE_MS = 2000;           // これより長く受信が無ければ「途絶」と表示する
  const DEFAULT_URL = "ws://sdv-pi.local:8765/";
  const KEY = "sdv.twin.url";
  const SAFETY = { normal: "NORMAL（正常）", degraded: "DEGRADED（縮退運転）", estop: "E-STOP（非常停止）" };
  const el = (id) => document.getElementById(id);
  const deg = (rad) => (rad * 180 / Math.PI).toFixed(1);

  const box = el("twinbox");
  if (!box) return;
  const url = el("twinUrl"), connectBtn = el("twinConnect"), disconnectBtn = el("twinDisconnect");
  const status = el("twinStatus"), info = el("twinInfo");

  let ws = null, hello = null, lastAt = 0, frames = [], lastSeq = 0, missed = 0, closedByUser = false;

  try { url.value = localStorage.getItem(KEY) || DEFAULT_URL; } catch { url.value = DEFAULT_URL; }

  function setStatus(text, cls) {
    status.textContent = text;
    status.className = "msg" + (cls ? " " + cls : "");
  }

  // https のページから家の Pi（暗号化なしの ws://）へは、ブラウザがつながせない（混在コンテンツ）。
  if (location.protocol === "https:") {
    el("twinHttps").hidden = false;
  }

  function setConnected(on) {
    connectBtn.disabled = on;
    disconnectBtn.disabled = !on;
    url.disabled = on;
  }

  function show(f) {
    el("tw_t").textContent = f.t.toFixed(2);
    el("tw_v").textContent = f.state.v.toFixed(2);
    el("tw_x").textContent = f.state.x.toFixed(2);
    el("tw_y").textContent = f.state.y.toFixed(2);
    el("tw_yaw").textContent = deg(f.state.yaw);
    el("tw_sc").textContent = deg(f.cmd.steer_angle);
    el("tw_in").textContent = `${f.input.throttle.toFixed(2)} / ${f.input.brake.toFixed(2)} / ${f.input.steer.toFixed(2)}`;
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
      info.textContent = `出どころ: ${SOURCES[m.source] ?? m.source}、${m.software}、${m.rate_hz} 回/秒、${m.read_only === false ? "鍵を知っている画面は操作できる（この画面の操作は段階 B-2）" : "読み取り専用"}`;
      setStatus("接続済み（受信待ち）", "ok");
      return;
    }
    if (m.type !== "state" || !hello) return;
    const now = performance.now();
    if (lastSeq && m.seq > lastSeq + 1) missed += m.seq - lastSeq - 1;
    lastSeq = m.seq;
    lastAt = now;
    frames.push(now);
    show(m);
  }

  function tick() {
    if (!ws || !hello) return;
    const now = performance.now();
    frames = frames.filter((t) => now - t < 1000);
    el("tw_rate").textContent = `${frames.length} 回/秒` + (missed ? `（取りこぼし ${missed}）` : "");
    if (lastAt && now - lastAt > STALE_MS) setStatus(`途絶: ${((now - lastAt) / 1000).toFixed(1)} 秒受信なし（表示は最後に受け取った値）`, "err");
    else if (lastAt) setStatus("接続済み・受信中", "ok");
  }
  setInterval(tick, 250);

  function connect() {
    const target = url.value.trim();
    if (!/^wss?:\/\//.test(target)) { setStatus("アドレスは ws:// で始めてください（例: " + DEFAULT_URL + "）", "err"); return; }
    try { localStorage.setItem(KEY, target); } catch { /* 保存できなくても接続はする */ }
    hello = null; lastAt = 0; frames = []; lastSeq = 0; missed = 0; closedByUser = false;
    info.textContent = "";
    setStatus("接続中…");
    try { ws = new WebSocket(target); } catch (e) { setStatus("接続できません: " + e.message, "err"); return; }
    setConnected(true);
    ws.onmessage = onMessage;
    ws.onerror = () => { /* 理由は onclose で出す（ブラウザは詳細を教えない） */ };
    ws.onclose = (ev) => {
      const wasOpen = hello !== null;
      ws = null; hello = null;
      setConnected(false);
      if (closedByUser) { if (!status.classList.contains("err")) setStatus("切断しました"); return; }
      if (ev.code === 1013) setStatus("Pi 側の接続数の上限です。ほかの画面を閉じてから再接続してください。", "err");
      else if (wasOpen) setStatus(`切断されました（${ev.code}${ev.reason ? "・" + ev.reason : ""}）`, "err");
      else setStatus("つながりませんでした。Pi で sdv-twin が --listen 0.0.0.0:8765 で動いているか、アドレス（ホスト名・ポート）が合っているか確かめてください。", "err");
    };
  }

  connectBtn.addEventListener("click", connect);
  disconnectBtn.addEventListener("click", () => { if (ws) { closedByUser = true; ws.close(); } });
  url.addEventListener("keydown", (e) => {
    // 画面全体のキー操作（Space で E-STOP、矢印でステア）に渡さず、入力欄の中だけで使う。
    e.stopPropagation();
    if (e.key === "Enter") connect();
  });
})();
