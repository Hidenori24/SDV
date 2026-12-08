# sdv-twin

Pi の状態を、同じ Wi-Fi にある PC のブラウザへリアルタイムで送る中継です。シミュレーションと実機のデジタルツイン（[#192](https://github.com/Hidenori24/SDV/issues/192)）の段階 A（[#193](https://github.com/Hidenori24/SDV/issues/193)。見る）と、段階 B-1（[#203](https://github.com/Hidenori24/SDV/issues/203)。**鍵を知っている PC が、Pi のシミュレーションを操作する**。設計は [ADR-0006](../../docs/adr/ADR-0006-twin-remote-drive.md)）にあたります。

```
PC のブラウザ（web/ をローカルで配信: http://localhost:8080/）
  └ 描画とシミュレーション（WASM）はすべて PC
       │ WebSocket（ws://<Pi のホスト名>:8765/）。Pi → PC の一方向
       ▼
Pi: sdv-twin（この crate）── 状態の出どころ: --source sim（Pi の上のシミュレーション）
```

- **Pi は状態を送るだけ**です。HTML は持たず、描画もしません
- **既定は読み取り専用**: ブラウザから届いたメッセージでは何も変わりません（無視します）。`--control-key` を付けて起動したときだけ、鍵を知っているブラウザが操作できます（下の「PC から操作する」）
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

### PC から操作する（`--control-key`、段階 B-1）
鍵を知っている PC 1 台が、**Pi の上のシミュレーション**を操作できます（実機のモーターには届きません。実機は B-3、[#205](https://github.com/Hidenori24/SDV/issues/205)）。

```sh
mkdir -p ~/.config/sdv-twin && chmod 700 ~/.config/sdv-twin
openssl rand -hex 32 > ~/.config/sdv-twin/control.key && chmod 600 ~/.config/sdv-twin/control.key
./target/release/sdv-twin --source sim --control-key ~/.config/sdv-twin/control.key --listen 0.0.0.0:8765
```
- 鍵は 32 バイト（16 進 64 文字）。**ファイルはモード 0600 で、自分の持ち物でないと起動しません**（グループ・他人が読めるなら拒否）。PC の画面には、その 16 進を貼ります（`cat ~/.config/sdv-twin/control.key` で表示して、コピーする）
- PC が送れるのは**ドライバー入力（throttle・brake・steer）と E-Stop の要求だけ**です。Pi のシミュレーションでは、ふだんの入力と同じように Safety・Watchdog・フェイルセーフを通ります。範囲外の値は拒否します
- **操作できるのは 1 台だけ**です。操作を取る（`claim`）と、Pi のシミュレーションがリセットされ（PC と同じ初期状態から始めるため）、内蔵のデモシナリオは止まります
- **時刻合わせ**: リセットのあと、Pi は**最初の操作（`drive`）が届くまで時刻を止めて待ちます**。画面は時刻を動かし始めた最初の周期に `drive` を送るので、そのあとの入力の変化は、両方でほぼ同じシミュレーション時刻に起きます（残るのは通信の揺れだけ。claim の往復の分はずれない）
- **送り続けている間だけ有効**（デッドマン）: 最後に受け入れた操作から **200 ms** 何も来なければ、操作は空き、Pi のシミュレーションは E-Stop を要求して止まります。離した（`release`）・接続が切れたときも同じです。一度操作されたあとは、デモシナリオには戻りません（止まったまま）
- 鍵が違うメッセージは捨てます。**続けて 10 回合わなければ、接続を切ります**（close 1008）
- 鍵を替えるときは、ファイルを作り直して `sdv-twin` を起動し直します

### 画面で操作して比べる（段階 B-2）
1. 下の「PC で」の手順で画面を開いて接続すると、`--control-key` 付きの Pi なら「鍵」の欄が出ます
2. 鍵を貼って「**操作を取る**」。この画面と Pi の両方のシミュレーションがリセットされ、この画面の入力（スライダー・キー・E-STOP）が 20 ms ごとに Pi にも送られます
3. 「**ずれ**」: 同じシミュレーション時刻の、この画面と Pi の位置の距離（いま・最大・平均）。「**遅れ**」: 送った操作が、Pi の状態に現れるまで（中央値。Pi の送信周期 50 ms の分を含む）。下の図に、この画面（太線）と Pi（細線）の軌跡を重ねて描きます
4. 「操作を離す」で終わります。**タブを隠す・ウィンドウからフォーカスを外すと、自分で離します**（送らなくなると、どのみち Pi は 200 ms で止まる）

- 操作中は、再生速度・一時停止・シナリオ・リセットを変えられません（時間の進み方が変わると比べられないため）。故障の注入はできます（この画面だけを故障させると、ずれが出る）
- **この画面の設定（Config）が既定値と違うと、ずれが出ます**（Pi のシミュレーションは既定値）。そのときは欄に注意が出ます
- 鍵は、既定ではタブを閉じるまで覚えます（`sessionStorage`）。「この PC に記憶する」でブラウザに保存します（`localStorage`）
- 鍵の計算（WebCrypto）は、`http://localhost` か https のページでしか使えません。**PC で `web/` を配信して `http://localhost:8080/` で開く**形で使います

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
| `input` | ドライバー入力。throttle・brake は 0〜1、steer は -1〜1（**左が +**。モデルと同じ符号。画面のスライダーは右が + なので、画面は反転して扱う） |
| `cmd` | アクチュエータへの指令。加速度・減速度は m/s²、舵角は rad（**左が +**） |
| `state` | 車両状態。位置は m、yaw は rad（左回りが +）、v は m/s、yaw_rate・wheel_omega は rad/s |
| `safety` | `estop`（E-Stop の要求）と `system_state`（`normal` / `degraded` / `estop`） |
| `host` | `--source vehicle` のときだけ。`apply_ok`（アクチュエータへの書き込みが成功したか）、`estop_input`（入力ピアからの E-Stop 要求） |

単位と符号は `sdv-core` と同じです。**項目を足すのは版の変更ではありません**（画面は知らない項目を無視します）。項目の名前・意味・単位を変える、または消すときは `proto` を上げます。

## 操作の形式（段階 B-1。v1 への追加なので `proto` は 1 のまま）
`--control-key` を付けたときだけです。設計の理由は [ADR-0006](../../docs/adr/ADR-0006-twin-remote-drive.md)。

Pi → PC:
```json
{"type":"hello", ..., "read_only":false, "control":{"nonce":"<16 バイトの 16 進。接続ごとに違う>","deadman_ms":200}}
{"type":"control_status","holder":"none"}                       // 接続直後と、変わったとき（you / other / none）
{"type":"control_status","holder":"you","reason":"claimed"}     // claim・release への返事（reason: claimed / busy / released）
{"type":"control_error","reason":"bad_tag"}                      // 受け付けなかった（bad_tag / stale / invalid）
{"type":"state", ..., "control":{"seq":123}}                     // 操作中だけ: その状態を作った操作の seq
```

PC → Pi:
```json
{"type":"claim","seq":1,"tag":"<8 バイトの 16 進>"}
{"type":"drive","seq":2,"throttle":0.3,"brake":0.0,"steer":-0.1,"estop":false,"tag":"..."}
{"type":"release","seq":57,"tag":"..."}
```

- `session_key = HMAC-SHA256(鍵, "sdv-twin/1 control" || nonce)`
- `tag = sdv-sec の frame_mac(session_key, data_id, seq, payload)` = `HMAC-SHA256(session_key, data_id (u16 BE) || seq (u32 BE) || payload)` の先頭 8 バイト
- `drive` の `steer` も**左が +**（モデルの符号。画面のスライダーの値を反転して送る）
- `data_id`: `claim` 0x5401、`drive` 0x5402、`release` 0x5403。`payload`: `drive` は throttle・brake・steer（f32 BE）と estop（u8）の 13 バイト、ほかは空。`drive` に `"gear"`（`"N"` / `"D"` / `"R"`、ADR-0007）を付けるときは、その後ろにギアの 1 バイト（0 N・1 D・2 R）を足して 14 バイト。付けないときは D（ギアのない古い画面と同じ）
- `seq` は接続ごとに 1 から増やす（3 種類で共通の 1 本）。Pi は、前に受け入れた値より大きいものだけ受け入れる。**MAC を確かめてから**数を進める
- 既知の値（テストベクタ）: [`tests/vectors/control_mac.json`](tests/vectors/control_mac.json)（Python の `hmac` で作成。Rust のテストが同じ値になることを確かめる。画面の WebCrypto も同じ値で確かめる）

## しないこと
- **実機のモーターを画面から動かす**（段階 B-3、[#205](https://github.com/Hidenori24/SDV/issues/205)。ADR-0006 の「決めてほしいこと」に答えをもらってから）。`--source vehicle` と `--control-key` は一緒に使えません
- **暗号化**: 中身は見えます（家の Wi-Fi が前提）。守るのは、操作のなりすまし・改ざん・再送です。`--listen 0.0.0.0` にすると、**同じネットワークの誰でも（その上で開いた任意のウェブページからも）状態を読めます**。信頼できないネットワークでは `0.0.0.0` にしないでください
- systemd のユニット（`sdv-twin` を常駐させる、`sdv-picarx` とのグループの設定）。手で起動する形から始める

## テスト
```sh
cargo test
```
- `tests/relay.rs`: 接続すると `hello` → シミュレーションの状態が届き、時刻と速度が進む / ブラウザからのメッセージで何も変わらず接続も切れない / 読まない PC がいても送り手と他の PC は止まらない / 接続数の上限 / 終了時に閉じる
- `tests/vehicle.rs`: 車両アプリの形式のデータグラムが、ブラウザに届く（指令・状態・Safety・書き込みの成否）/ 壊れたもの・版の違うもの・大きすぎるものは捨てて数える / 前のソケットは置き換え、ほかのファイルは上書きしない（モード 0660）
- 送る側（`sdv-picarx` の `telemetry`）: 実際に出した指令を 5 周期ごとに送る / 受け手がいなくても、読まない受け手でも、制御の周期を待たせない
- `tests/control.rs`: Python で作った既知の値と MAC が一致する / 鍵を知っているクライアントが操作すると Pi のシミュレーションがその入力で動き、claim でリセットされ、release で E-Stop / 操作は 1 台だけで、持っている接続が切れればすぐ空く / 送るのをやめると 200 ms で空いて止まる / 違う鍵は拒否、10 回で切断 / 同じ・古い seq、別の接続で録ったものは拒否 / 範囲外は拒否 / 鍵ファイルはモード 0600 で 64 桁だけ
- `tests/control.rs` にはさらに: claim のあと、最初の操作が来るまで Pi の時刻が止まっている
- 画面の欄は `e2e/` のブラウザのテストが、このバイナリを起動して確かめます（接続 → 状態の表示と更新 → 切断 / 画面の MAC が既知の値と一致、-0 を +0 で送る / 違う鍵は断られ、正しい鍵で操作すると両方が同じ入力で動いてずれが小さい、離すと Pi は止まる、タブが隠れると離す）
