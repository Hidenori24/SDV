# sdv-twin

Pi の状態を、同じ Wi-Fi にある PC のブラウザへリアルタイムで送る**読み取り専用の中継**です。シミュレーションと実機のデジタルツイン（[#192](https://github.com/Hidenori24/SDV/issues/192)）の段階 A（[#193](https://github.com/Hidenori24/SDV/issues/193)）にあたります。

```
PC のブラウザ（web/ をローカルで配信: http://localhost:8080/）
  └ 描画とシミュレーション（WASM）はすべて PC
       │ WebSocket（ws://<Pi のホスト名>:8765/）。Pi → PC の一方向
       ▼
Pi: sdv-twin（この crate）── 状態の出どころ: --source sim（Pi の上のシミュレーション）
```

- **Pi は状態を送るだけ**です。HTML は持たず、描画もしません
- **読み取り専用**: ブラウザから届いたメッセージでは何も変わりません（無視します）
- 制御のプロセスとは別のプロセスです（制御のプロセスにネットワークを持ち込まない）。遅い PC や止まった PC があっても、状態の出どころを待たせません（それぞれの PC には、まだ送っていない最新の状態だけを送ります。間は飛ばします）
- 状態の出どころは 2 つです
  - `--source sim`: `sdv-core` のシミュレーションを Pi の上で実時間で回す（内蔵のデモシナリオを 10 秒ごとに繰り返す）。**車体がなくても、Pi → PC の経路を試せます**
  - `--source vehicle`: 車両アプリ（`sdv-picarx`）が、**実際にアクチュエータへ出した指令**（出力の保持や試験適用の制限を通したあと）と、そのときの入力・車両状態・Safety・書き込みの成否を、同じ Pi のローカルなソケットに送ってくるのを中継します（下の「車両アプリの状態を見る」）

## 使い方

### Pi で
```sh
cd SDV/rust/sdv-twin
cargo build --release
./target/release/sdv-twin --source sim --listen 0.0.0.0:8765
```
- `--listen` を付けないと `127.0.0.1:8765`（Pi 自身からしかつながらない）です。**PC からつなぐには `0.0.0.0:8765` を明示します**
- `--rate-hz N` で 1 秒あたりの送信回数（1〜100、既定 20）。制御は 10 ms 周期のまま、送るのを間引きます
- 同時に接続できるブラウザは 8 つまでです
- Ctrl+C で止まります

### 車両アプリの状態を見る（`--source vehicle`）
```
sdv-picarx（制御。ネットワークなし）──Unix datagram（ローカル、送りっぱなし）──▶ sdv-twin ──WebSocket──▶ PC
```
1. `sdv-twin` を先に起動し、受け取るソケットを作らせます（パスは任意。下は例）
   ```sh
   mkdir -p ~/sdv-run && chmod 700 ~/sdv-run
   ./target/release/sdv-twin --source vehicle --vehicle-socket ~/sdv-run/vehicle.sock --listen 0.0.0.0:8765
   ```
2. `sdv-picarx` の設定ファイルに、同じパスを `telemetry_socket` として書きます（[`rust/sdv-picarx/README.md`](../sdv-picarx/README.md) の設定の表）
   ```json
   "telemetry_socket": "/home/<ユーザー名>/sdv-run/vehicle.sock"
   ```
3. 画面で接続すると、出どころが「車両アプリ（実機に出した指令）」になり、「実機の出力」の行（書き込みの成否、入力の E-STOP 要求）が出ます

- **制御には影響しません**: `sdv-picarx` は 5 周期ごと（1 秒に 20 回）に 1 つ送るだけで、待ちません。`sdv-twin` が動いていない・遅れているときは、その分を捨てて数えるだけです
- ソケットは `sdv-twin` が作り、**グループに書き込みを許します（0660）**。`sdv-picarx` を別のユーザーで動かすときは、そのユーザーを `sdv-twin` を動かすユーザーのグループに入れ、ソケットのあるフォルダにも入れるようにします。最初は同じユーザーで両方を動かすのが簡単です
- 前に残ったソケットは置き換えます。ソケット以外のファイルがそのパスにあれば、起動しません（上書きしない）
- 形式の版が違うもの・壊れたもの・大きすぎるもの（2048 バイト超）は捨てます。版の違いは 1 回だけ警告します（`sdv-twin` と `sdv-picarx` を同じコミットにそろえる）
- `t` は車両アプリが動き始めてからの周期の数を秒にしたもの、`tick` はその周期の数です。速度や位置は、入力ピア（センサー・推定器）が送ってきた値そのままです（[#161](https://github.com/Hidenori24/SDV/issues/161)。推定器はまだない）

### PC で
ブラウザの画面（`web/`）を **PC の上で http で配信**して開きます。GitHub Pages など **https のページからは、家の Pi（暗号化なしの `ws://`）にはつながりません**（ブラウザが混在コンテンツとして止めます）。画面にもその旨が出ます。

```sh
git clone https://github.com/Hidenori24/SDV.git && cd SDV
# 画面が読み込むシミュレーション（WASM）を作って web/ に置く（Rust と wasm32 のターゲットが要る）
rustup target add wasm32-unknown-unknown
cargo build --release --target wasm32-unknown-unknown --manifest-path rust/sdv-core/Cargo.toml
cp rust/sdv-core/target/wasm32-unknown-unknown/release/sdv_core.wasm web/
cd web && python3 -m http.server 8080
```
- ブラウザで `http://localhost:8080/` を開き、右の欄の「**実機（Pi）の状態を見る**」を開いて、接続先に `ws://<Pi のホスト名>.local:8765/`（例: `ws://sdv-pi.local:8765/`）を入れて「接続」
- `.local` の名前で見つからないときは、Pi の IP アドレスを使います（Pi の上で `hostname -I`）
- 「接続済み・受信中」になり、t（Pi の上のシミュレーションの時刻）が進めば成功です。画面のシミュレーション（PC 側）とは別に動いています（並べて比較するのは段階 B）
- 接続先は、ブラウザに記憶されます

### うまくいかないとき
| 画面の表示 | 原因と対処 |
|---|---|
| 「つながりませんでした」 | Pi で `sdv-twin` が `--listen 0.0.0.0:8765` で動いているか。アドレス（ホスト名・ポート）。PC と Pi が同じ Wi-Fi か（ゲスト用の Wi-Fi は端末どうしの通信を止めることがあります） |
| 「https で開かれているため…」 | GitHub Pages などで開いています。上の手順で PC から配信して `http://localhost:8080/` を開きます |
| 「形式の版が合いません」 | 画面と Pi のソフトの版が違います（どちらかだけ更新した）。同じコミットにそろえます |
| 「途絶: … 秒受信なし」 | Pi の `sdv-twin` が止まった、Wi-Fi が切れた、など。表示は最後に受け取った値のままです |
| 「接続数の上限です」 | 9 つ目の画面です。ほかの画面を閉じます |

## 通信の形式（v1）

WebSocket のテキストメッセージで、中身は JSON です。接続すると最初に `hello` が 1 つ、その後は `--rate-hz` の周期で `state` が届きます（下の数値は例）。

```json
{"type":"hello","proto":1,"software":"sdv-twin 0.1.0","source":"sim","rate_hz":20,"read_only":true}
```

```json
{"type":"state","seq":42,"tick":210,"t":2.1,
 "input":{"throttle":0.2,"brake":0.0,"steer":0.2},
 "cmd":{"drive_accel":0.6,"brake_decel":0.0,"steer_angle":0.057},
 "state":{"x":2.58,"y":0.01,"yaw":0.07,"v":2.09,"yaw_rate":0.13,"wheel_omega":20.9},
 "safety":{"estop":false,"system_state":"normal"}}
```

| 項目 | 意味 |
|---|---|
| `proto` | 形式の版。**画面は自分の知らない版なら接続を切り、そう表示します**（画面と Pi は別々に更新されうるため） |
| `seq` | 送った `state` の通し番号。飛びがあれば、その PC が取りこぼした（遅くて間を飛ばした）数 |
| `tick` | 状態の出どころが動き始めてからの 10 ms 周期の数 |
| `t` | 状態の出どころの時刻 [s]（シミュレーションはシナリオを繰り返すたびに 0 に戻る） |
| `input` | ドライバー入力。throttle・brake は 0〜1、steer は -1〜1（**右が +**、運転者から見た向き） |
| `cmd` | アクチュエータへの指令。加速度・減速度は m/s²、舵角は rad（**左が +**） |
| `state` | 車両状態。位置は m、yaw は rad（左回りが +）、v は m/s、yaw_rate・wheel_omega は rad/s |
| `safety` | `estop`（E-Stop の要求）と `system_state`（`normal` / `degraded` / `estop`） |
| `host` | `--source vehicle` のときだけ。`apply_ok`（アクチュエータへの書き込みが成功したか）、`estop_input`（入力ピアからの E-Stop 要求） |

単位と符号は `sdv-core` と同じです。**項目を足すのは版の変更ではありません**（画面は知らない項目を無視します）。項目の名前・意味・単位を変える、または消すときは `proto` を上げます。

## しないこと（段階 A の範囲）
- **画面から Pi への操作**（段階 B）。操作を受け付ける前に、認証（`sdv-sec` の MAC）、通信が切れたら止まること、最終の安全判断は Pi 側、を決めます
- **認証・暗号化**: 読み取り専用なので、家の Wi-Fi で暗号化なしから始めています。`--listen 0.0.0.0` にすると、**同じネットワークの誰でも（その上で開いた任意のウェブページからも）状態を読めます**。信頼できないネットワークでは `0.0.0.0` にしないでください
- systemd のユニット（`sdv-twin` を常駐させる、`sdv-picarx` とのグループの設定）。手で起動する形から始める
- 実機とシミュレーションのずれの計算（段階 B）

## テスト
```sh
cargo test
```
- `tests/relay.rs`: 接続すると `hello` → シミュレーションの状態が届き、時刻と速度が進む / ブラウザからのメッセージで何も変わらず接続も切れない / 読まない PC がいても送り手と他の PC は止まらない / 接続数の上限 / 終了時に閉じる
- `tests/vehicle.rs`: 車両アプリの形式のデータグラムが、ブラウザに届く（指令・状態・Safety・書き込みの成否）/ 壊れたもの・版の違うもの・大きすぎるものは捨てて数える / 前のソケットは置き換え、ほかのファイルは上書きしない（モード 0660）
- 送る側（`sdv-picarx` の `telemetry`）: 実際に出した指令を 5 周期ごとに送る / 受け手がいなくても、読まない受け手でも、制御の周期を待たせない
- 画面の欄は `e2e/` のブラウザのテストが、このバイナリを起動して確かめます（接続 → 状態の表示と更新 → 切断）
