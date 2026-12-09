# 実機 FOTA ライブデモの手順

同じネットワークにある PiCar-X を、ブラウザから運転し、FOTA でソフトを入れ替え、Config の数字を変えるデモです。設計は [fota-live-demo.md](../design/fota-live-demo.md)、実装計画は [fota-live-demo-plan.md](../design/fota-live-demo-plan.md)。

> **実機ではまだ誰も通していません**（2026-12-01 時点）。PC 側・車側のソフトは、Linux の 1 台の上で `tools/demo/local_check.sh` を通しています（下の「家で通す前の確認」）。つまずいたら、そのまま教えてください。

```
見ている人の端末（ブラウザ）── http://<PC>:8080/ ──▶ PC: sdv-demo-server（署名・配信・中継。署名鍵はここだけ）
                                                         ▲ WebSocket（:8090）。指示には MAC と counter（鍵は接続ごと）
                                                         │
                                  Pi: sdv-car-agent（root）── 入力ソケット ──▶ 車両アプリ sdv-picarx
                                        └─ sdv-fota install / launcher の再起動 ──▶ A/B・試験起動・確定 / ロールバック
```

## 準備（1 回だけ）

前提: Pi は [pi_bringup.md](pi_bringup.md) の段階 1（FOTA の置き場所）まで済み、較正（[tools/pi/calib](../../tools/pi/calib/README.md)）の値が `~/picarx-calib.json` にあること。PC は Rust（rustup）と Python 3 が入っていること。

**較正の値を、運転用に戻しておきます。** 較正の途中では `max_forward_power: 1.0`、`minimum_duty` = `maximum_duty` にしていることがあります。そのままだと、パッドを少し押しただけで一定の強さで回ります。`tools/pi/calib/set.py` で次のようにしてから、`fota_provision.sh` を打ちます（値は例）:

```sh
tools/pi/calib/set.py motor.minimum_duty 0.3          # 回り始めた値
tools/pi/calib/set.py motor.maximum_duty 0.5          # 机の上なら控えめに
tools/pi/calib/set.py vehicle.max_forward_power 0.3   # 全体の上限（画面から運転する間は 0.3 まで。下の注）
```

- **画面から運転する間の出力の上限は、最初は較正した範囲の 30%（`max_forward_power` 0.3）です**（ADR-0006、2026-12-08 に決定）。`fota_provision.sh` は、較正の値がこれより大きければ 0.3 にして入れます
- **上限は、あとから画面（「3. 数字（Config・出力の上限）を変える」→「出力の上限」）で変えられます**。ただし、この車の**天井**（既定 0.6）より上は、車が受け付けません。天井を変えるのは Pi で、わざと: `SDV_MAX_FORWARD_POWER_CEILING=0.8 tools/pi/fota_provision.sh ...`（入れ直しても、画面で決めた上限は天井以下なら残ります）
- **速度を測れないうちは、タイヤを浮かせた状態でだけ運転します**（同上）。画面の速度は、指令からの推定で、測った値ではありません。床で走らせるのは、速度を測れるようになってから（#161）

### 1. PC（Mac / Linux）

```sh
git clone https://github.com/Hidenori24/SDV.git && cd SDV
tools/demo/server_setup.sh --address <PC の IP アドレス>     # Mac なら: ipconfig getifaddr en0
```

- `sdv-fota-sign`（署名）と `sdv-demo-server` をビルドし、鍵（`demo-keys/`。git には入らない）を作ります
- **Linux の PC なら、Pi のイメージ（v1.0 / v1.1 / broken）もここで作ります**（クロスビルド、`tools/demo/build_pi_images.sh`）。初回だけ `rustup target add aarch64-unknown-linux-gnu` と `sudo apt-get install gcc-aarch64-linux-gnu libc6-dev-arm64-cross` が要ります。足りなければ何が要るかを表示して、Pi で作る手順（下の 2）を案内します。Mac では Pi で作ります
- クロスビルドしたイメージは PC の glibc（Ubuntu 24.04 なら 2.39）を要ります。Pi（trixie）は 2.41 なので動きます。それより古い Pi なら `SDV_PI_GLIBC=<Pi の ldd --version>` を付けると、動かないイメージは作らずに止まります
- 最後に、Pi で打つコマンド（公開鍵と MAC の鍵の入ったもの）が表示されます。控えておきます
- 署名の seed（`demo-keys/seed.hex`）は PC から出しません。Pi へ渡すのは、公開鍵と MAC の鍵だけです
- `--address` は、**Pi から見たこの PC の IP** です（`hostname -I`）。`localhost` にすると、車がパッケージを取れません（`curl failed: exit status: 7`）

**鍵を写したくないとき（台の上だけ）**: PC で `--dummy-keys` を付けると、リポジトリに載っている固定の鍵（`deploy/demo/dummy-keys.json`）を使います。Pi でも `tools/pi/fota_provision.sh --server <PC の IP> --dummy-keys` とすれば、鍵を写す手間も、写し間違い（BadMac や「署名が合いません」）もなくなります。**この鍵はだれでも読めるので、だれでも更新を署名でき、車を動かせます。** タイヤを浮かせた台の上だけで使います。サーバは、ダミーの鍵で動いている間、起動のたびに注意を表示します。前に作った鍵は `demo-keys/*.before-dummy` に残ります。

```sh
tools/demo/server_setup.sh --address <PC の IP アドレス> --dummy-keys
```

### 2. Pi

```sh
umask 022
cd ~/SDV && git pull
tools/pi/build_demo_images.sh            # 3 つの版（v1.0 / v1.1 / broken）と、エージェントなどをビルド。数分かかります
```

PC でイメージを作れなかったとき（Mac など）だけ、PC で Pi のイメージを取ってきます（Pi でビルドしたイメージを使いたいときは、PC で `--no-images` を付けると `demo-images/` をそのままにします）:

```sh
scp '<ユーザー>@sdv-pi.local:sdv-demo-images/sdv-picarx-*' demo-images/
```

**前の超音波センサーで速度を測る（任意。#161）**: 先に配線を確かめます。Robot HAT の D2（トリガ）・D3（エコー）は、Pi 5 では 27・22 です（2026-12-08 に実機で確認）。手をセンサーの前で動かして、距離が追いかければ合っています:

```sh
rust/sdv-picarx/target/release/sdv-picarx-ultrasonic --trigger 27 --echo 22 --count 30
```

合っていれば、下の `fota_provision.sh` の前に `SDV_ULTRASONIC=27:22` を付けます（付けなければ、速度は指令からの予測だけ）。画面の速度の見出しが「速度（超音波で測定）」になり、前までの距離が出ます。**タイヤを浮かせて走らせると、測った速度は 0 のまま**です（車は地面に対して動いていない）。更新の前の「止まっている」の判定にも、測った値が使われます。

較正の `tools/pi/calib/host.sh` が動いていれば止めてから（同じ GPIO を使うため）、Pi で、PC に表示されたコマンドを打ちます:

```sh
tools/pi/fota_provision.sh --server <PC の IP> --public-key <hex> --mac-key <hex>
# 超音波センサーも使うとき:
SDV_ULTRASONIC=27:22 tools/pi/fota_provision.sh --server <PC の IP> --public-key <hex> --mac-key <hex>
```

- 実行用のユーザー `sdv-app`、`/usr/bin` の道具、`/etc/sdv-picarx/vehicle.json`（較正の値。駆動の上限も較正の `max_forward_power` のまま）、最初のイメージ（v1.0 を slot a）、公開鍵、systemd（launcher とエージェント）を入れます
- もう一度打っても、設定を入れ直すだけです（確定した版は消しません）

### 3. PC でサーバを動かす

```sh
rust/sdv-demo/target/release/sdv-demo-server --config demo-server.json
```

- Mac では、初回に「受信接続を許可しますか」と聞かれます。**許可**します（Pi と見ている人の端末からつなぐため）
- 同じネットワークの端末のブラウザで `http://<PC の IP>:8080/` を開きます。「サーバ: 接続」「車: 接続」になれば準備完了です

### 4. あとで Pi のソフトを新しくする（PC から。Linux の PC）

PC で `git pull` したら、Pi に入らずに、Pi の FOTA の外にあるソフト（車のエージェント、`sdv-fota`、launcher、health、systemd のユニットと設定）を新しくできます:

```sh
tools/demo/update_pi.sh --pi <ユーザー>@<Pi の IP>
```

- PC でクロスビルドし（`tools/demo/build_pi_images.sh --tools`）、`ssh` で Pi の `~/sdv-bundle` に送って、そこで `fota_provision.sh` を打ちます。Pi で sudo のパスワードを聞かれます
- **Pi でのビルドも `git pull` も要りません**（Pi に Rust の道具が無くても動きます）
- PC のアドレスと鍵は、PC の `demo-server.json` と `demo-keys/` から取ります（`server_setup.sh` のあと）。アドレスを変えるなら `--address`
- 超音波センサーの線は、Pi に入っているものを引き継ぎます（変えるなら `SDV_ULTRASONIC=27:22`、外すなら `SDV_ULTRASONIC=`）。出力の上限と較正も、入っているものが残ります
- 車両アプリ（スロットのイメージ）は、今までどおり画面から FOTA で入れ替えます。ここで送るイメージは、FOTA をまだ初期化していない Pi にだけ使います
- MAC の鍵は、`ssh` のコマンドの引数で Pi に渡ります（Pi の上では一瞬 `ps` に見えます）。台の上で使う前提です

## デモの順番（例）

**最初は、タイヤを浮かせて通します。** HAT の電源スイッチに手が届くようにしておきます。

1. **運転**: ギアの D を選び、パッドを押して少し前へ。指を離すと止まることを見せる。画面を開いたとき、車を再起動したとき、E-Stop のあとは N（走らない）なので、先にギアを選ぶ
1. **後退**（ADR-0007。速度を測れるまではタイヤを浮かせて）: R を選び、パッドを押すと後ろへ回る。D↔R は、車が止まって 0.5 秒たってから入る。それまで画面のギアは「止まるまで D のまま。走りません」と出て、パッドを押しても回らない
2. **v1.1 を入れる**: 署名 → 取得 → 検査 → 書き込み → 再起動 → 試験起動（ここでステアが 2 回振れる）→ 確定。LED は速い点滅に（LED は `led_line` を設定したときだけ。下の「未確認」）
3. **数字（Config）を変える**: 最大角を 10 度などに。範囲外（例: 80 度）は、送る前に画面が止める
4. **壊れた版**: 試験起動で health に合格せず、自動で元の版に戻る
5. **改ざんした更新**: 中身が署名と合わず、車が検査で拒否する（書きかけの分は捨てられ、今の版のまま）
6. **E-Stop**: 押すと、解除するまで走れない。ギアは N に戻り、解除のあと D か R を選び直す
7. **出力の上限を変える**（タイヤを浮かせて、回り方を見ながら）: 0.3 → 0.4 など。天井より上は、画面が送らず、送っても車が拒否する
8. **較正を直す**（止まっていて、タイヤを浮かせて）: まっすぐのときタイヤが横を向いていたら「中立 −1°」「中立 +1°」で、まっすぐになるまで寄せる（押すたびに車へ送り、車両アプリが再起動してタイヤを新しい中立に戻す）。振れ幅・ステアの向き・前進のときの左右の向き（High / Low）も同じ所で変えられる。確定した値は Pi の較正ファイル（`~/picarx-calib.json`）にも書くので、`fota_provision.sh` を打ち直しても残る。デューティ（`minimum_duty` / `maximum_duty`）は、出力の上限を迂回できてしまうので画面からは変えない（ADR-0006。Pi の `tools/pi/calib/set.py` で）

版番号は毎回 1 つ上がります（1.2.0、1.3.0 …）。車は、今より古い版番号の更新を拒否するためです（ダウングレードの防止）。画面の「v1.0」も、新しい版番号で入ります。

## 家で通す前の確認（Linux、Pi なし）

```sh
tools/demo/server_setup.sh --address 127.0.0.1
tools/demo/local_check.sh
```

本物の `sdv-demo-server`・`sdv-car-agent`・`sdv-fota`・`sdv-fota-launcher` を、一時フォルダの中だけで動かし、画面の代わりの Node のスクリプトでボタンを押します。車両アプリは、小さなシェルスクリプトのイメージで代用します。2026-12-01 には、次の 15 項目が全部通りました:

- 車がつながる、状態が届く
- 運転が入力に届き、推定速度が上がる。動いている間の更新は拒否される。指示が途絶えると止まる
- v1.1 が確定し、車の版が変わる。壊れた版はロールバック。改ざんは拒否（`PayloadHashMismatch`）
- 範囲内の Config は確定、範囲外は送られない
- 出力の上限: 天井以下は確定、天井より上は車が拒否
- 較正: 車の値が届く。範囲内は確定して較正ファイルにも書かれる。範囲外は車が拒否、向きが ±1 でなければ送られない
- E-Stop が届き、デッドマンの時間を過ぎても残り、解除できる
- 車は N で始まり、ギアのない指示では動かない。E-Stop のあとは N を選ぶまで R を受け付けない。R で入力に R が届き、推定速度が負になる。車が選んだギアと入っているギアを報告する（2026-12-08 に追加）

## うまくいかないとき

画面がつながらない（車のエージェントが止まっている、PC に届かない）ときは、Pi で `tools/pi/doctor.sh` を打ちます。データ領域・サービスと最後のエラー・ソケットの置き場・鍵の指紋・PC に届くか・車両の設定・イメージを順に確かめ、✗ の行に直し方を出します（何も変えません）。

| 症状 | 見るところ |
|---|---|
| 画面が「サーバ: 未接続」 | PC で `sdv-demo-server` が動いているか。開いたアドレスが `http://<PC>:8080/` か（https では、つながりません） |
| 「車: 未接続」 | Pi で `journalctl -u sdv-car-agent -f`。`/etc/sdv-demo/agent.json` の `server_ws` が PC のアドレスか。Mac のファイアウォール（Ubuntu で ufw を有効にしているなら `sudo ufw allow 8080,8090/tcp`）で受信を許可したか。**PC と Pi のソフトの版がそろっているか**（車は接続ごとに鍵を作るので、片方だけ古いと、つながっても「車: 未接続」のままになる。両方で `git pull` してビルドし直す） |
| ボタンを押すと「署名できません」 | PC の `demo-images/` に `sdv-picarx-1.0` などがあるか |
| 更新が「拒否」: 署名が合わない | Pi の公開鍵と PC の鍵が違う。`server_setup.sh` を打ち直したなら、`fota_provision.sh` も打ち直す |
| 「出力の上限の署名が合いません」 | 同じく、Pi の `agent.json` の `config_public_key_hex` と PC の鍵が違う。台の上なら、両方で `--dummy-keys` にするのが早い |
| 較正が「確定（ただし … には書けません）」 | 車には効いているが、Pi の較正ファイルに書けなかった。`/etc/sdv-demo/agent.json` の `calibration_file` がそのファイルか（`fota_provision.sh` を打ち直すと入る）。そのままだと、次に `fota_provision.sh` を打ったとき前の較正に戻る |
| 「署名できません: … がありません」 | PC の `demo-images/` にイメージが無い。Linux の PC なら `tools/demo/build_pi_images.sh`（足りない道具を表示します）。Mac なら Pi の `~/sdv-demo-images/sdv-picarx-*` を `scp` で持ってくる |
| 更新が試験起動で必ず戻る（`version GLIBC_2.xx not found`） | PC でクロスビルドしたイメージが、Pi より新しい glibc を要る。Pi で `ldd --version` を見て、PC で `SDV_PI_GLIBC=<その版> tools/demo/build_pi_images.sh`（止まったら Pi でビルド） |
| 「パッケージを取れません: curl failed: exit status: 7」 | `demo-server.json` の `public_base_url` が `localhost` など。Pi から見た PC の IP にして、サーバを起動し直す（起動時にも注意が出る） |
| 車が動かない、更新が進まない | まず画面の「6. 車の診断」。launcher が active か、車両アプリが READY か、データ領域がマウントされているか、`/run/sdv-picarx` の持ち主が `sdv-app` か。launcher が止まっていれば、ログの最後の行が理由 |
| 画面の「5. 鍵」に ✗ がある | その行の鍵が PC と車で違う。✗ の行の操作は車が拒否する（MAC → 運転と指示が BadMac、署名 → Config・出力の上限・FW の更新が「署名が合いません」）。台の上なら、両方で `--dummy-keys` にするのが早い |
| 「指示を拒否しました（BadMac）」 | Pi の `/etc/sdv-demo/mac.key` と PC の `demo-keys/mac.key` が違う（`sdv-demo-server` を動かしたフォルダの `demo-keys/` が使われる）。両方で `sha256sum` を比べ、違えば PC の値を Pi に書いて `sudo systemctl restart sdv-car-agent` |
| `sdv-fota-launcher` が `chown ... Operation not permitted` で起動しない、または `cannot bind vehicle health socket: Permission denied` をくり返す | 古い `sdv-fota-launcher.service`。`git pull` して `fota_provision.sh` を打ち直す（`/run/sdv-picarx` を tmpfiles で作る版） |
| 再起動のあと「/var/lib/sdv-fota is not mounted」 | ファイルをループデバイスにする形で、つなぎ直しのユニットが無い。`git pull` して `fota_provision.sh` を打ち直す（`sdv-fota-loop.service` が入る） |
| 試験起動がいつも元に戻る | `journalctl -u sdv-fota-launcher -f`。車両アプリが起動できているか（GPIO が使用中、I2C、設定） |
| 更新が「止まってから」と拒否される | 運転を止めて 2 秒待つ（推定速度が 0 になるまで） |

## 未確認のこと

- 実機での通し（Pi の上の `fota_provision.sh` を含む）
- Robot HAT の LED の GPIO の番号。分かったら、`/etc/sdv-picarx/vehicle.json` に `"led_line": <番号>` を足す（足さなければ、LED は点滅しない。振りは見える）
- 試験起動の時間（署名の `trial_ms` 5000 ms）の中で、車両アプリが起動して振りを終えられるか
