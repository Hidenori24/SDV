# PiCar-X の較正（tools/pi/calib）

車両アプリ（`sdv-picarx`）の設定にある、モーターとステアの値を実機で測るための道具です（[#160](https://github.com/Hidenori24/SDV/issues/160)）。値を 1 つ変えては、決まった指令を数秒だけ送って、車の動きを見る、を CUI でくり返します。

| コマンド | やること |
|---|---|
| `init.sh` | 較正の出発点（駆動 0、ステアの振れ幅 5°、中立 0°）を `~/picarx-calib.json` に置く。既にあれば上書きしない |
| `host.sh` | 車両アプリを動かし、止まるたびに起動し直す。起動のたびに設定を読み直し、モーターの PWM を 0 にしてから入力を待つ |
| `set.py` | 値を 1 つ変える。引数なしなら今の値を表示する。車両アプリが拒む値（振れ幅の合計が 90° を超えるなど）は書かない |
| `probe.py` | 決まった指令（ステア、スロットル、E-Stop）を数秒だけ送って止める。スロットルは 0.5、時間は 10 秒まで |

`probe.py` が送り終わると、車両アプリは「入力が古い」としてモーターを止めて終わり、`host.sh` が 1 秒後に起動し直します。そのため、**値を変えたら、次の `probe.py` から効きます。**

## 安全

- **タイヤを浮かせます。** 車体の下に箱などを入れて、どのタイヤも床に触れないようにします
- HAT の電源スイッチに、いつでも手が届くようにします。おかしいと思ったら、スイッチを切ります
- HAT を充電しながら動かします（電池が少ないと、モーターを回したときに Pi が落ちることがあります）
- `probe.py` の送る車両の状態（速度 0）は、測った値ではありません。較正のためだけに使います

## 準備

```sh
umask 022
cd ~/SDV
tools/pi/calib/init.sh
tmux
```

tmux の窓を 2 つ使います（`Ctrl+b` → `c` で新しい窓、`Ctrl+b` → 番号で切り替え）。

```sh
# 窓 0: 車両アプリ（動かしたままにする）
tools/pi/calib/host.sh
# 窓 1: ここで set.py と probe.py を打つ
tools/pi/calib/set.py
```

## 1. ステアの中立

前輪がまっすぐ前を向く角度を探します。駆動は 0 のままなので、後輪は回りません。

```sh
tools/pi/calib/probe.py --steer 0
```

- 前輪が右か左に向いていたら、`steering_center_degrees` を 1〜2° ずつ変えて、もう一度送ります
  ```sh
  tools/pi/calib/set.py vehicle.steering_center_degrees 3
  tools/pi/calib/probe.py --steer 0
  ```
- まっすぐになった値が、中立です

## 2. ステアの向きと、端までの角度

```sh
tools/pi/calib/probe.py --steer 1
tools/pi/calib/probe.py --steer -1
```

- `--steer 1` で前輪が**右**に切れなければ、向きを反転します: `set.py vehicle.steering_direction -1`
  （ここでは `steer` の正を右とします。シミュレータでの向きと合わせるのは、このあとの確認で行います）
- `max_steering_servo_degrees` を 5 → 10 → 15° と少しずつ増やし、そのたびに `--steer 1` と `--steer -1` を送ります
- 前輪が機械の端に当たる、またはサーボが「ジー」と鳴り続けたら行き過ぎです。そこから数度戻した値にします
- 中立の角度の絶対値と、端までの角度の合計は 90° までです（`set.py` が確かめます）

## 3. 後輪の向き

ここから後輪が回ります。**タイヤが浮いていることを、もう一度確かめます。**

```sh
tools/pi/calib/set.py motor.maximum_duty 0.3
tools/pi/calib/set.py vehicle.max_forward_power 0.3
tools/pi/calib/probe.py --throttle 0.2 --seconds 2
```

- 後輪が 2 つとも前に回れば合っています
- 左の後輪が逆に回るなら `set.py motor.left_forward_high false`（`true` なら `false`、`false` なら `true` にする）。右も同じく `motor.right_forward_high`
- 片方が回らないときは、MOTOR 1 / MOTOR 2 の線を見ます

## 4. 回り始める強さ（minimum_duty）と上限（maximum_duty）

```sh
tools/pi/calib/set.py motor.minimum_duty 0.05
tools/pi/calib/probe.py --throttle 0.05 --seconds 2
```

- 小さなスロットルで後輪が回らなければ、`minimum_duty` を 0.05 ずつ上げます。後輪がゆっくり回り始めた値を `minimum_duty` にします
- `maximum_duty` は、机の上で試すうちは 0.3〜0.5 にしておきます（大きくすると、床に置いたときに速すぎます）
- `max_forward_power` は、全体の上限です。最初に床で走らせるときは 0.3 くらいから始めます

## 5. 止まることを確かめる

```sh
tools/pi/calib/probe.py --throttle 0.2 --estop --seconds 2    # E-Stop: 後輪は回らないこと
tools/pi/calib/probe.py --throttle 0.2 --seconds 3            # 送り終わったら、後輪が止まること
```

- 2 つ目で、後輪が回っている途中に `Ctrl+C` を押しても止まることを確かめます（入力が途絶えるので、車両アプリが止めます）
- **止まらなかったら、すぐに HAT の電源を切ります。** それは不具合なので、作業ログに残します

## 終わったら

- `tools/pi/calib/set.py` で今の値を表示して、作業ログ（`docs/notes/pi_bringup_log.md`）に残します
- 窓 0 の `host.sh` を `Ctrl+C` で止めます
- この値を、車両アプリの本番の設定（FOTA で使う `/etc/sdv-picarx/vehicle.json`）に写すのは、別の手順です
