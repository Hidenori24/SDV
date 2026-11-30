# 実機 FOTA ライブデモ 実装計画

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 同じネットワークの別 PC のブラウザから、PiCar-X を運転し、FOTA でソフトを入れ替え、Config の数字を変えられるデモを作る。

**Architecture:** PC で `sdv-demo-server`（画面の配信、署名、パッケージの置き場、WebSocket の中継）を動かす。Pi では `sdv-car-agent`（root）がサーバに WebSocket でつなぎ、運転の指示を車両アプリの入力ソケットへ流し、更新の指示で `sdv-fota install` と launcher の再起動を行う。車両アプリ（`sdv-picarx`）には、版ごとの見た目（起動時のステアの振り、LED）と、Config ファイルの読み込みを足す。

**Tech Stack:** Rust（既存の crate と同じ 2021 edition）、`tungstenite`（`sdv-twin` と同じ）、`tiny_http`（新規。静的ファイルとパッケージの配信）、`sdv-sec`（HMAC-SHA256、Ed25519 の検証）、`sdv-core`（Config の検査、`VehicleRuntime::new`）、素の HTML / JS と `sdv_core.wasm`。

**Spec:** `docs/design/fota-live-demo.md`（#202、承認済み）

## Global Constraints

- 署名鍵（seed）は PC にだけ置く。Pi に置くのは公開鍵（`/etc/sdv-fota/trusted-keys`）と、指示の MAC の鍵だけ
- 車への指示（運転・FW・Config）は全部、`HMAC-SHA256(mac_key, counter || body)` と、増える一方の `counter` を付ける。合わなければ捨てる
- 運転のデッドマン: 0.3 秒、指示が来なければスロットル 0。入力ソケットへは 20 ms ごとに送り続ける
- 画面のスロットルは 0〜0.5。ステアは -1〜1
- 更新を始める条件: スロットル 0 が 2 秒続き、推定速度が 0.02 m/s 以下
- FOTA の版番号は上がる一方（`package.rs` の Downgrade の検査）。サーバが毎回 `1.<n>.0` の `n` を 1 つ上げる。`security_version` は 1
- `sdv-fota-sign` の互換の値: `--config-schema 1 --signal-if-version 1 --trial-ms 5000`。エージェントの `sdv-fota install` も同じ値
- 版ごとの見た目はビルドのときの環境変数 `SDV_DEMO_VARIANT` で決める: `1.0`（点滅 1000 ms、振り 1 回）、`1.1`（点滅 250 ms、振り 2 回）、`broken`（health が READY にならない）。未設定は、今までどおり（振りも LED も無し）
- 起動時の振りは、試験起動中も許す。ただし駆動は 0、E-Stop がかかっていない、入力の推定速度が 0.02 m/s 以下、のときだけ
- 既存の動き（振りも LED も無い通常のビルド、`SDV_TRIAL_SLOT` の出力止め）を変えない。既存のテストは全部通す

## Review Focus

- **サーバが落ちた・Wi-Fi が切れた**: 車はデッドマンで 0.3 秒以内にスロットル 0。エージェントは再接続を試し続ける（Task 5 のテスト `drive_command_expires_after_deadman`）
- **古い・同じ counter の指示（リプレイ）**: 捨てて、運転も更新もしない（Task 4 `replayed_counter_is_rejected`）
- **運転中に更新ボタンが押された**: 「止まってから」と返して始めない（Task 5 `update_refused_while_moving`）
- **画面から範囲外の数字（Config）**: サーバでもエージェントでも `sdv_core::config` の検査で拒否（Task 6 `config_out_of_range_is_rejected`）
- **車両アプリが再起動している間の入力ソケット不在**: エージェントは送信エラーで止まらず、送り続ける（Task 5 `missing_input_socket_does_not_stop_relay`）

---

### Task 1: 版ごとの見た目（`sdv-picarx` の demo モジュール）

**Files:**
- Create: `rust/sdv-picarx/src/demo.rs`
- Modify: `rust/sdv-picarx/src/lib.rs`（`pub mod demo;`）

**Interfaces:**
- Produces:
  - `pub enum Variant { None, V1_0, V1_1, Broken }`、`pub fn Variant::from_build() -> Variant`（`option_env!("SDV_DEMO_VARIANT")`）、`pub fn Variant::from_label(label: Option<&str>) -> Variant`（テスト用）
  - `pub fn Variant::blink_period_ms(self) -> Option<u32>`（1000 / 250 / 1000 / None）、`pub fn Variant::swings(self) -> u32`（1 / 2 / 1 / 0）、`pub fn Variant::health_never_ready(self) -> bool`（Broken だけ true）
  - `pub struct Greeting`、`pub fn Greeting::new(swings: u32, max_steer_rad: f32) -> Greeting`、`pub fn Greeting::next(&mut self) -> Option<f32>`（10 ms ごとに呼ぶ。振っている間は舵角 rad、終われば None）
  - `pub fn Greeting::is_done(&self) -> bool`

- [ ] **Step 1: 失敗するテストを書く**（`demo.rs` の `#[cfg(test)]`）
  - `variant_labels`: `from_label(None) == Variant::None`、`Some("1.0") == V1_0`、`Some("1.1") == V1_1`、`Some("broken") == Broken`、`Some("x") == None`
  - `greeting_sequence`: `Greeting::new(1, 0.3)` の出力列が、中立 30 回 → +0.3 を 30 回 → -0.3 を 30 回 → 中立 30 回 → None。`new(2, 0.3)` は右左を 2 回くり返して 180 回 → None
  - `no_greeting_when_zero_swings`: `new(0, 0.3).next() == None`
- [ ] **Step 2: 落ちることを確かめる** `cargo test --manifest-path rust/sdv-picarx/Cargo.toml demo::` → コンパイルエラー
- [ ] **Step 3: 実装する**（1 区間 30 周期 = 300 ms）
- [ ] **Step 4: 通ることを確かめる**（同じコマンド）
- [ ] **Step 5: コミット** `feat(picarx): 版ごとの見た目（起動時の振りと点滅）の部品`

### Task 2: 車両アプリに振り・LED・壊れた版・Config ファイルをつなぐ

**Files:**
- Modify: `rust/sdv-picarx/src/main.rs`（`HostConfig` に `#[serde(default)] led_line: Option<u32>` と `#[serde(default)] core_config: Option<PathBuf>`、`HealthReportingPlatform` に `greeting: Option<Greeting>`、`RuntimeHealth` に `never_ready: bool`）
- Create: `rust/sdv-picarx/src/linux_led.rs`（`LinuxLed::open(chip: &Path, line: u32) -> io::Result<LinuxLed>`、`fn set(&mut self, on: bool) -> io::Result<()>`）
- Modify: `rust/sdv-picarx/README.md`（設定の表に 2 項目）

**Interfaces:**
- Consumes: Task 1 の `Variant`、`Greeting`
- Produces: 設定の `core_config`（ADR-0003 の Config JSON のパス。無ければ `VehicleRuntime::default()`）。読めない・検査で落ちる Config では起動しない（エラーで終わる）

- [ ] **Step 1: 失敗するテストを書く**（`main.rs` の tests）
  - `greeting_overrides_steering_even_in_trial_but_never_drive`: 試験起動のモードで、振りの間は `steer_angle_cmd` が振りの値、`drive_accel_cmd == 0.0`、振りが終わると `ActuatorCmd::default()`
  - `greeting_is_suppressed_by_estop_or_motion`: `safety.estop == true` または推定速度 0.05 のとき、振りの値を使わない（今までどおり）
  - `broken_variant_is_never_healthy`: `never_ready == true` なら、周期が回っていても `is_healthy() == false`
  - `core_config_is_validated_before_start`: `max_steer_angle_rad: 5.0` の Config は `load_core_config` が Err
- [ ] **Step 2: 落ちることを確かめる** `cargo test --manifest-path rust/sdv-picarx/Cargo.toml` → 新しいテストが落ちる
- [ ] **Step 3: 実装する**
  - `fn load_core_config(path: &Path) -> Result<sdv_core::config::Config, String>`（`config::parse` を使う）
  - `HealthReportingPlatform::apply`: 振りが残っていて条件を満たすなら、`ActuatorCmd { steer_angle_cmd: g, ..Default::default() }` を、試験起動の出力止めより前に使う
  - LED は `led_line` があるときだけ。`blink_period_ms` で、周期の数から点灯 / 消灯を決める。LED の失敗は警告だけ（制御を止めない）
  - 振りの舵角は Config の `steering.max_steer_angle_rad`
- [ ] **Step 4: 通ることを確かめる** `cargo test --manifest-path rust/sdv-picarx/Cargo.toml`（既存も全部）
- [ ] **Step 5: コミット** `feat(picarx): 起動時の振り・LED・壊れた版・Config ファイルを車両アプリにつなぐ`

### Task 3: 指示の形式と MAC（新 crate `sdv-demo` の protocol）

**Files:**
- Create: `rust/sdv-demo/Cargo.toml`、`rust/sdv-demo/src/lib.rs`、`rust/sdv-demo/src/protocol.rs`

**Interfaces:**
- Produces:
  - `pub enum CarCommand { Drive { throttle: f32, steer: f32, estop: bool }, InstallFw { package_url: String, label: String, version: String }, ApplyConfig { config_json: String, signature_hex: String }, Hello }`（serde、`#[serde(tag = "type", rename_all = "snake_case")]`）
  - `pub struct Envelope { pub counter: u64, pub body: String, pub mac_hex: String }`
  - `pub fn seal(key: &[u8], counter: u64, cmd: &CarCommand) -> Envelope`、`pub fn open(key: &[u8], last: &mut u64, env: &Envelope) -> Result<CarCommand, ProtocolError>`
  - `pub enum CarEvent { Status { active_version: String, trial_version: Option<String>, driving: bool, speed_estimate: f32, estop: bool, config_generation: u32 }, Progress { step: Step, detail: String }, Rejected { reason: String } }`、`pub enum Step { Fetch, Verify, Write, Restart, Trial, Healthy, Committed, RolledBack, Rejected }`
  - 車 → サーバの `CarEvent` には MAC を付けない（表示だけに使う）

- [ ] **Step 1: 失敗するテストを書く**
  - `seal_then_open_round_trips`
  - `tampered_body_is_rejected`（body の 1 文字を変える → `ProtocolError::BadMac`）
  - `replayed_counter_is_rejected`（同じ counter を 2 回 → 2 回目は `ProtocolError::Replay`）
  - `drive_values_are_clamped_by_open`（throttle 0.9 → `ProtocolError::OutOfRange`、steer 1.5 も同じ）
- [ ] **Step 2〜4**: `cargo test --manifest-path rust/sdv-demo/Cargo.toml protocol::` で落ちる → 実装 → 通る（MAC は `sdv_sec::hmac_sha256(key, counter.to_be_bytes() ++ body)`、比較は `sdv_sec::ct_eq`）
- [ ] **Step 5: コミット** `feat(demo): 車への指示の形式と MAC`

### Task 4: 車のエージェント — 運転の中継と速度の推定

**Files:**
- Create: `rust/sdv-demo/src/relay.rs`、`rust/sdv-demo/src/estimate.rs`

**Interfaces:**
- Produces:
  - `pub struct DriveRelay`、`pub fn DriveRelay::new(deadman: Duration) -> Self`、`pub fn command(&mut self, now: Instant, throttle: f32, steer: f32, estop: bool)`、`pub fn frame(&mut self, now: Instant) -> DriveFrame`（`DriveFrame { throttle, steer, estop }`。デッドマンを過ぎたら throttle 0・steer 0。estop は解除の指示まで残る）
  - `pub struct SpeedEstimate`、`pub fn step(&mut self, dt_s: f32, throttle: f32) -> f32`（一次遅れ、時定数 0.5 s、最高 `max_speed_mps * throttle`。throttle 0 で 0 に向かう）
  - `pub fn input_packet(sequence: u64, sampled_at_ns: u64, frame: DriveFrame, v: f32) -> String`（`linux_input` の JSON 形式。`vehicle` は v 以外 0）
  - `pub fn is_stationary(&self, now: Instant) -> bool`（throttle 0 が 2 秒、推定速度 ≤ 0.02）

- [ ] **Step 1: 失敗するテストを書く**
  - `drive_command_expires_after_deadman`（0.29 s では throttle を保ち、0.31 s で 0）
  - `estop_latches_until_released`
  - `speed_estimate_decays_to_zero`
  - `update_refused_while_moving`（throttle 0.3 の直後は `is_stationary == false`、0 にして 2.1 s 後かつ推定 ≤ 0.02 で true）
  - `input_packet_matches_linux_input_schema`（`sdv_picarx` は依存に入れない。JSON の鍵の集合を `linux_input.rs` のテストの文字列と同じにする）
- [ ] **Step 2〜5**: 落ちる → 実装 → 通る → コミット `feat(demo): 運転の中継（デッドマン・E-Stop）と速度の推定`

### Task 5: 車のエージェント本体（`sdv-car-agent`）

**Files:**
- Create: `rust/sdv-demo/src/bin/sdv-car-agent.rs`、`rust/sdv-demo/src/agent.rs`
- Create: `deploy/systemd/sdv-car-agent.service`、`deploy/demo/agent.example.json`

**Interfaces:**
- Consumes: Task 3（`open`、`CarCommand`、`CarEvent`）、Task 4
- Produces: 設定 `AgentConfig { server_ws: String, mac_key_file: PathBuf, input_socket: PathBuf, fota_state_root: PathBuf, launcher_service: String, health_program: PathBuf, health_socket: PathBuf, core_config: PathBuf, config_public_key_hex: String, max_speed_mps: f32, config_schema: u32, signal_if_version: u32 }`
- 更新の手順（`agent.rs`、外のコマンドは `trait System { fn run(&mut self, program: &str, args: &[String]) -> io::Result<(i32, String)>; fn fetch(&mut self, url: &str, dest: &Path) -> io::Result<()>; }` で差し替えてテストする）
  - FW: `is_stationary` でなければ `Rejected` → fetch → `sdv-fota install ...` → `systemctl restart <launcher_service>` → `sdv-fota status` を 0.5 s ごと、最長 30 s → active_version が新しい版なら `Committed`、元の版のままなら `RolledBack`
  - Config: Ed25519 の署名（`sdv_sec::ed25519_verify`）→ `sdv_core::config::parse` → 前の Config を `<core_config>.prev` に残して置き換え → 再起動 → health が 5 s 以内に READY なら確定、ならなければ前に戻して再起動、`RolledBack`

- [ ] **Step 1: 失敗するテストを書く**（偽の `System` で）
  - `fw_update_commits_when_status_shows_new_version`
  - `fw_update_reports_rollback_when_version_stays`
  - `install_failure_is_reported_as_rejected`（`sdv-fota install` が 1 を返す → `Rejected` に stderr の要約）
  - `config_with_bad_signature_is_rejected`、`config_out_of_range_is_rejected`
  - `config_restored_when_health_fails`
  - `missing_input_socket_does_not_stop_relay`（送信の失敗を数えるだけ）
- [ ] **Step 2〜4**: 落ちる → 実装 → 通る。本体の `main` は、WebSocket の再接続（1 s ごと）、20 ms の送信の糸、更新の糸を持つ
- [ ] **Step 5: コミット** `feat(demo): 車のエージェント（運転の中継、FW と Config の更新）`

### Task 6: 更新サーバ（`sdv-demo-server`）

**Files:**
- Create: `rust/sdv-demo/src/bin/sdv-demo-server.rs`、`rust/sdv-demo/src/server.rs`、`deploy/demo/server.example.json`

**Interfaces:**
- Consumes: Task 3
- Produces: HTTP `:8080`（`web/` の静的ファイル、`GET /packages/<id>.sdvf`）、WebSocket `:8090`（最初のメッセージ `{"role":"ui"}` か `{"role":"car"}`）
- 画面 → サーバの操作: `{"op":"drive","throttle","steer","estop"}`、`{"op":"install","variant":"1.0"|"1.1"|"broken"|"tampered"}`、`{"op":"config","max_steer_angle_rad":x}`
- サーバ → 画面: 車の `CarEvent` をそのまま、加えて `{"type":"queue","busy":bool}`、`{"type":"car","connected":bool}`
- 設定 `ServerConfig { web_dir, images_dir, sign_program, seed_file, key_id, mac_key_file, listen_http, listen_ws, public_base_url }`。`images_dir` に `sdv-picarx-1.0`、`sdv-picarx-1.1`、`sdv-picarx-broken` を置く

- [ ] **Step 1: 失敗するテストを書く**
  - `next_version_increases_from_car_status`（車の active が `1.4.0` → 次は `1.5.0`）
  - `only_one_update_at_a_time`（実行中の 2 つ目は `busy`）
  - `config_out_of_range_is_rejected`（`max_steer_angle_rad: 5.0` は送らない）
  - `tampered_package_differs_after_signing`（署名のあと 1 バイト変える）
  - `drive_rate_limit_drops_excess`（同じ画面から 100 Hz で来ても、車へは 50 Hz まで）
- [ ] **Step 2〜4**: 落ちる → 実装 → 通る。署名は `sign_program`（`sdv-fota-sign`）を子プロセスで呼ぶ。Config の署名は `sdv_sec::ed25519_sign`（`sdv-sec` の `sign` 機能。サーバだけで有効にする）
- [ ] **Step 5: コミット** `feat(demo): 更新サーバ（配信、署名、中継）`

### Task 7: 画面（`web/fota-live.html` / `fota-live.js`）

**Files:**
- Create: `web/fota-live.html`、`web/fota-live.js`
- Modify: `web/index.html`（リンクを 1 つ）

**Interfaces:**
- Consumes: Task 6 の WebSocket の操作とイベント、`sdv_core.wasm` の `sdv_derived_json_for`
- 画面の部品: 接続の状態 / 運転（スロットルとステアのパッド、押している間だけ送る、E-Stop と解除）/ FW の 4 つのボタン（v1.0・v1.1・壊れた版・改ざん）/ Config の数字（ステアの最大角、WASM で検査して範囲外は送れない）/ タイムライン（Fetch → Verify → Write → Restart → Trial → Healthy → Committed / RolledBack / Rejected）/ 車の版・試験中の版・推定速度

- [ ] **Step 1: 失敗するテストを書く**（`e2e/` の既存の Playwright の形に合わせる）
  - `fota-live shows car disconnected without server`（サーバが無いと「未接続」）
  - `drive pad sends only while pressed`（偽の WebSocket で、離したあとに送らない）
- [ ] **Step 2〜4**: 落ちる → 実装 → 通る（`npx playwright test e2e/fota-live.spec.*`）
- [ ] **Step 5: コミット** `feat(web): 実機 FOTA のライブ画面（運転・FW・Config）`

### Task 8: Pi と PC の準備のスクリプトと、デモの手順書

**Files:**
- Create: `tools/pi/fota_provision.sh`（`fota-pi5-operations.md` の「Provision the first image」以降を、確認しながら実行。#206）
- Create: `tools/pi/build_demo_images.sh`（Pi の上で 3 つの版をビルドして、`~/sdv-demo-images/` に置く）
- Create: `tools/demo/server_setup.sh`（PC: `sdv-fota-sign` と `sdv-demo-server` のビルド、seed と MAC の鍵の作成、公開鍵の表示）
- Create: `docs/notes/fota_live_demo.md`（PC と Pi の準備、デモの順番、うまくいかないとき）

- [ ] **Step 1**: `bash -n` と `shellcheck`（あれば）で通す
- [ ] **Step 2**: x86 の Linux で、PC 側（サーバ）と Pi 側（エージェント、偽の `sdv-fota`）を同じマシンで動かし、画面から FW の更新が `Committed` まで流れることを確かめる（手順書の「家で通す前の確認」に書く）
- [ ] **Step 3: コミット** `docs(demo): 準備のスクリプトとデモの手順書`
