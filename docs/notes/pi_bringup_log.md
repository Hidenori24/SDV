# 実機の作業ログ（Raspberry Pi 5 / PiCar-X）

実機で試したこと、起きたこと、分かったことを日付ごとに残します。手順そのものは [pi_bringup.md](pi_bringup.md) と [pi_bringup_phone.md](pi_bringup_phone.md) にあり、ここで見つかったことは、そちらにも反映します。

- 事実と推測を分けます。推測には「推測」、確かめていないことには「未確認」と書きます
- ユーザー名・パスワード・Wi-Fi の名前は伏せます

## 2026-12-01: 初回の起動と、確認スクリプトの初回実行

### 構成

| 項目 | 内容 |
|---|---|
| 本体 | Raspberry Pi 5 Model B Rev 1.0（メモリ 8 GB） |
| 車体 | PiCar-X（Robot HAT V4）。組み立て済み。Pi は HAT の電池から給電 |
| OS | Raspberry Pi OS Lite (64-bit)、Debian 13 (trixie)、カーネル 6.18.50+rpt-rpi-2712、glibc 2.41 |
| SD への書き込み | スマホ（EtchDroid）。初回の設定は `bootfs` の `user-data` / `network-config`（cloud-init）を手で書いた |
| ネットワーク | スマホのテザリング（2.4 GHz） |
| Rust | 1.100.1（rustup の stable） |
| リポジトリ | `2ac87ed` |

### 経過

1. **起動**: ホスト名とユーザーは `user-data` のとおりに作られた（`user-data` は読まれている）
2. **Wi-Fi につながらない**: テザリングの機器一覧に Pi が出てこない。モニターをつなぐと、ログイン画面の IP アドレスは `127.0.1.1` だけ
   - `nmcli con show` に Wi-Fi の接続が無く、有線の `Wired connection 1` だけ。**`network-config` の Wi-Fi の設定が反映されていない**
   - `rfkill list` は Wi-Fi・Bluetooth とも `Soft blocked: no`（止められてはいない）
   - `network-config` の中身は、テザリングの名前・パスワードと一致していた。字下げも正しかった
   - `sudo nmcli dev wifi connect <SSID> password <パスワード>` で、すぐにつながった
   - `cloud-init status --long` は `degraded done`。警告は `Could not find module named cc_netplan_nm_patch` の 1 つだけ
   - `/var/log/cloud-init.log` では、`network-config` の Wi-Fi の設定は読まれていた。`renderer: NetworkManager` と書いたが、cloud-init は優先順位で `netplan` を選び、`netplan generate` を実行していた（`Selected renderer 'netplan' from priority list: ['netplan', 'network-manager']`）
   - **原因は推測**: Raspberry Pi OS の設定が呼ぶ `cc_netplan_nm_patch`（netplan の出力を NetworkManager 向けに直す処理と見ている）が見つからず、NetworkManager から使える接続ができなかった。未確認。`/etc/netplan/` と `/run/NetworkManager/system-connections/` の中身を見て確かめる
3. **SSH**: Mac から `ssh <ユーザー>@sdv-pi.local` で入れた（`.local` の名前で引けた）
4. **道具を入れる**: `apt install git build-essential curl tmux`、rustup で Rust を入れ、`git clone`
5. **I2C が有効になっていない**: `user-data` に `rpi:` → `i2c: true`（`interfaces:` を挟まない形）と書いたが、`/dev/i2c-*` が無い。cloud-init の資料の例は `rpi:` → `interfaces:` → `i2c: true` の形（推測: 書き方の違いで無視された）
6. **確認スクリプト**（`tools/pi/bringup_check.sh`）: 全体で 74 秒。結果は下の表

```
== summary  (Raspberry Pi 5 Model B Rev 1.0, Debian GNU/Linux 13 (trixie), 2ac87ed)
  PASS     0s  64-bit aarch64 system
  INFO     0s  glibc 2.41: the prebuilt CI binaries (sdv-aarch64-binaries) can run here
  PASS    16s  build sdv-fota
  PASS    16s  build sdv-picarx
  PASS     4s  test sdv-sec
  PASS    14s  test sdv-core
  FAIL     6s  test sdv-fota
  FAIL    15s  test sdv-picarx
  PASS     3s  FOTA dry run
  PASS     0s  sdv-picarx-discover
```

### 分かったこと

**テストの失敗は、どちらも「グループから書き込めるフォルダ」を安全チェックが拒否したもの**だった。`umask 022` と `chmod -R go-w <リポジトリ>` のあとで動かし直すと、全部通った（下の「再実行」）

| crate | 落ちたテスト | エラー |
|---|---|---|
| sdv-fota | `tests/linux_backend.rs` の 54 本中 38 本 | すべて `UnsafeStatePath` |
| sdv-picarx | `tests/ecu_process_coordinator.rs` の 26 本中 3 本 | すべて `UnsafeWorkerExecutable("…/target/debug/sdv-picarx-ecu-worker")` |

- 落ちた sdv-picarx の 3 本は、このファイルで `spawn_workers`（`target/debug` のワーカーを起動する）を使う 3 本と、ちょうど一致する
- `UnsafeWorkerExecutable` は、ワーカーの実行ファイルから `/` までのフォルダのどれかが、グループかほかの人から書き込めるときに返る（root 所有で sticky の `/tmp` などは例外）。`UnsafeStatePath` も、状態のフォルダやファイルが書き込める権限を持つときに返る
- Debian 13（trixie）は pam_umask の `usergroups` を有効にしていて、ユーザー名と主グループ名が同じユーザーがログインすると umask が `0002` になる（Debian の [Bug#1111714](https://bugs.debian.org/1111714)。リリースノートに載っていないという報告）。今回のユーザーもユーザー名と主グループ名が同じ
- CI（GitHub Actions）はログインしたシェルではないので umask は `0022`。x86-64 の Linux で通ったときも同じ。そのため実機で初めて出た
- FOTA のドライランは通った。ドライランのスクリプトは自分で `umask 077` にしているので、上の説明と合う

**再実行**（同じコミット `2ac87ed`。コードは変えず、`umask 022` と `chmod -R go-w <リポジトリ>` だけをした）

```
== summary  (Raspberry Pi 5 Model B Rev 1.0, Debian GNU/Linux 13 (trixie), 2ac87ed)
  PASS     0s  64-bit aarch64 system
  INFO     0s  glibc 2.41: the prebuilt CI binaries (sdv-aarch64-binaries) can run here
  PASS     0s  build sdv-fota
  PASS     1s  build sdv-picarx
  PASS     0s  test sdv-sec
  PASS     0s  test sdv-core
  PASS     4s  test sdv-fota
  PASS    10s  test sdv-picarx
  PASS     2s  FOTA dry run
  PASS     0s  sdv-picarx-discover
total: 17s
RESULT: OK
```

- **sdv-picarx の結合テスト（ワーカーのプロセスを起動して、10 ms の周期の期限を見るもの）が、本物の aarch64 で初めて通った。** CI ではエミュレーションのため、コンパイルしかしていなかったもの
- 2 回目なので、ビルドはほぼ 0 秒（1 回目のビルドが残っている）

**デバイス**

- `sdv-picarx-discover` で、Pi 5 の GPIO（RP1、40 ピンのヘッダー）は `/dev/gpiochip0`（`pinctrl-rp1`、54 本）として見えた
- ほかに SoC（BCM2712）側の `gpiochip10`（32 本）・`gpiochip11`（17 本）・`gpiochip12`（6 本）・`gpiochip13`（4 本）。電源ボタン、Wi-Fi・Bluetooth、SD、HDMI などで、車には使わない
- `/dev/gpiochip4` は `gpiochip0` へのシンボリックリンクだった（`ls -l /dev/gpiochip*` で確認）。`sdv-picarx-discover` の一覧に出てこないのは、そのため
- どの `gpiochip` も `root:gpio` の `crw-rw----`。`gpio` グループに入っていないと開けない
- I2C のデバイスは無し（I2C が無効のため。上の 5.）

### この日に直したこと

- `tools/pi/bringup_check.sh`: 自分では `umask 022` で動く。リポジトリとその上のフォルダに、グループかほかの人から書き込めるものがあれば、`directory permissions` を FAIL にして、直し方を表示する
- pi_bringup.md: `git clone` の前に `umask 022` を打つ手順と、うまくいかないときの行を足した
- pi_bringup_phone.md: `rpi:` の書き方を `interfaces:` を挟む形に直した。Wi-Fi が反映されないときの直し方を足した

### 次にやること

- I2C: `sudo raspi-config nonint do_i2c 0` と再起動で、`/dev/i2c-1`・`/dev/i2c-11`・`/dev/i2c-13`・`/dev/i2c-14` が出た。Robot HAT のアドレスが見えるかは、`i2cdetect -y 1` で確かめる
- `network-config` が反映されなかった原因を、上の推測のとおり確かめる
- `sdv-picarx-discover | head` で `Broken pipe (os error 32)` が出た。パイプが閉じたときは、エラーにせず静かに終わるほうがよい（小さな改善）

## 2026-12-01（続き）: 段階 1 の置き場所を、フォーマットせずに用意した

- USB メモリはフォーマットせず、`/srv/sdv-fota.img`（1 GiB）を ext4（ラベル `SDV_FOTA`）にして、ループデバイスでつないだ
- `losetup` は `/dev/loop1` を返した。直後の `ls -l /dev/disk/by-label/SDV_FOTA` は `No such file or directory`（udev がラベルの名前を作る前に見た、と見ている）
- それでも `var-lib-sdv\x2dfota.mount` を有効にすると、`findmnt` は `/var/lib/sdv-fota` ← `/dev/loop1`（ext4、`rw,nosuid,nodev,noatime`）を示した
- 手順書には、`ls` の前に `sudo udevadm settle` を入れた
- 再起動するとループデバイスは外れる。そのときは `losetup` と mount ユニットの `start` をやり直す

## 2026-12-01（続き）: 段階 2a、出力ゼロで車両アプリを実機で動かした

- `i2cdetect -y 1`: 問題なし（Robot HAT が I2C で見えた、と本人が確認）
- 設定は `pi5.disabled.example.json` の `gpio_chip` を `/dev/gpiochip0` にしただけ（駆動の出力は 0）
- `sdv-picarx` と `tools/pi/hold_input.py`（E-Stop をかけたまま速度 0 を送る）を同時に動かした。入力は約 35 秒で 1762 フレーム
- `sdv-picarx-health` は `READY`（成功しても何も表示しないので、`&& echo READY` で確かめた）
- 入力を止めると、車両アプリは `Cycle { source: Sample { source: Input(StaleInput), .. } }` で止まった。**入力が途絶えたら止まる**ことを、実機で確かめられた
- I2C・GPIO・周期の遅れのエラーは出なかった


## 2026-12-01（続き）: 較正の道具（tools/pi/calib）を初めて使った

- `host.sh` を動かすと `cannot open motor direction GPIO lines: ... Errno(16)` がくり返し出た。段階 2a で動かした `sdv-picarx` が残っていて、モーターの向きの GPIO（23・24）を握っていた（推測。止めたら起動できた）。`host.sh` は、起動してすぐに止まるのが 3 回続いたら、くり返さずに止まるようにした
- `probe.py` を送るたびに、車両アプリは `StaleInput` で止まり、`host.sh` が起動し直す流れは、想定どおりに動いた
- ステア: 前輪は少し動いた。振れ幅 5〜10° では動きが小さく、向きは確かめられていない
- 後輪: 回らなかった。手順書の数字が小さすぎた。強さ ＝ スロットル × `max_forward_power`、デューティ ＝ `minimum_duty` ＋ 強さ ×（`maximum_duty` − `minimum_duty`）なので、0.2 × 0.3 × 0.3 で約 1.8% にしかならなかった。手順書を、`max_forward_power` を 1 にして `minimum_duty` と `maximum_duty` を同じ値にそろえる形に直した

## 2026-12-08: 生の更新のデモ（fota_provision.sh）を実機で通した

- 超音波センサー: `sdv-picarx-ultrasonic --trigger 27 --echo 22` で、手を動かすと距離が追いかけた。Robot HAT の D2・D3 は、Pi 5 では 27・22 で合っていた
- 再起動のあと、`fota_provision.sh` が「/var/lib/sdv-fota is not mounted」で止まった。ループデバイスが外れていたため。手で `losetup`・`udevadm settle`・mount ユニットの `start` をして進めた。起動のたびにつなぎ直す `sdv-fota-loop.service` を足した
- `sdv-fota-launcher.service` の `ExecStartPre` の `chown` が `Operation not permitted` で失敗した。`CapabilityBoundingSet=CAP_SETUID CAP_SETGID` が `ExecStartPre` にもかかり、`CAP_CHOWN` が無いため。`ExecStartPre=+` にして通った
- そのあと、launcher の本体が `status=1` で終わった。中の車両アプリが `cannot bind vehicle health socket: Permission denied` で落ちていた。`RuntimeDirectory=` のフォルダは、systemd がコマンドを起動するたびに `User=`（root）の持ち物へ戻すので、`ExecStartPre` の `chown` が本体の起動時に消されていた。`/run/sdv-picarx` は `RuntimeDirectory=` をやめた
- 次に、起動前に `rm -rf /run/sdv-picarx` する形にしたら、`Device or resource busy` で失敗した。ホストにはマウントも残ったプロセスも無かった。`+` 付きのコマンドもサービスの名前空間の中で動き、そこでは `ReadWritePaths=` でこのフォルダがマウント点になっている、と見ている。フォルダは起動時に tmpfiles（`deploy/tmpfiles/sdv-picarx.conf`）で `sdv-app` の持ち物として作り、launcher は中身だけを消す形にした
- PC のサーバとつながったあと、画面に「指示を拒否しました（BadMac）」が並んだ。PC と Pi の MAC の鍵が違うときの表示
- `/run/sdv-picarx` を tmpfiles で作る版にしたあと、launcher が動き、**画面から車が動いた**（タイヤを浮かせて）
- 前後が逆だった（左右のモーターの向きが両方とも逆）。ステアの振れ幅も小さかった（較正のときの小さい値のまま）。`set.py` で `motor.left_forward_high false`・`motor.right_forward_high true`・`vehicle.max_steering_servo_degrees 25` にして直った。前輪は中立でもかなり横にずれていた（`steering_center_degrees` を合わせる。画面から較正できるようにする: #235）
- 署名が `sdv-fota-sign: No such file or directory` で失敗した。PC の `demo-images/` にイメージが無かった（Pi から `scp` していなかった）。サーバは、イメージが無いことをそのまま言うようにした
- 車がパッケージを取れなかった（`curl failed: exit status: 7`）。`demo-server.json` の `public_base_url` が `http://localhost:8080` だった。サーバは起動時に注意を出すようにした
- 鍵の写し間違いが続いたので、台の上で使うダミーの鍵（`--dummy-keys`）を足した。実機ではまだ試していない
