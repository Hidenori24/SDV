# Raspberry Pi の初回セットアップと、車体なしでできる確認

Raspberry Pi 本体と SD カードがある状態から、**車体（PiCar-X / Robot HAT）をつながずに**確かめられることを先に済ませる手順です（[#186](https://github.com/Hidenori24/SDV/issues/186)。親は [#160](https://github.com/Hidenori24/SDV/issues/160)）。

> **この手順は実機ではまだ誰も通していません。** スクリプト（`tools/pi/bringup_check.sh`）は x86-64 の Linux で通ることを確認していますが、Pi の上での動作・所要時間は未確認です。OS の書き込みや `raspi-config` の部分は、Raspberry Pi の一般的な手順をもとに書いています。つまずいた箇所があれば、そのまま教えてください（手順書を直します）。

## 全体の流れ

| 段階 | 必要なもの | やること | 危険 |
|---|---|---|---|
| **0（この文書）** | Pi、SD カード、電源、ネットワーク | OS を入れる → ビルド → テスト → FOTA のドライラン | なし（何も動かない。システムにも書かない） |
| 1 | + USB メモリ（または SD の空きパーティション） | FOTA のデータボリュームと systemd で、車両アプリを FOTA の管理下で起動する | 低（モーターはつながっていない） |
| 組み立て | + PiCar-X のキット | SunFounder の説明書どおりに組み立てる（サーボの 0° 合わせを含む）。SunFounder のサンプルで、モーターとサーボが動くことを確かめる | あり（タイヤを浮かせる） |
| 2 | + 組み立てた PiCar-X（Robot HAT） | このプロジェクトのソフトで I2C / GPIO の確認、較正、E-Stop とフェイルセーフの確認 | **あり（車が動く）。タイヤを浮かせて始める** |

段階 0・1 と組み立ては並行して進められます（段階 0・1 は車体を使わないため）。

段階 1・2 は、この文書の末尾と [fota-pi5-operations.md](../design/fota-pi5-operations.md)、[`rust/sdv-picarx/README.md`](../../rust/sdv-picarx/README.md) に続きます。

## 段階 0: Pi だけで確かめる

### 1. OS を SD カードに書き込む
パソコンで [Raspberry Pi Imager](https://www.raspberrypi.com/software/) を使います。

> **パソコンが無いとき**は、Android のスマホから書き込めます。[pi_bringup_phone.md](pi_bringup_phone.md) で SD の書き込みから SSH で入るところまで進めてから、下の「2. ログインして、道具を入れる」に戻ってください。

- **OS は Raspberry Pi OS Lite (64-bit) の最新版（Debian 13 "Trixie" ベース）**: Imager で「Raspberry Pi OS (other)」→ **Raspberry Pi OS Lite (64-bit)**。画面は使わないので Lite（デスクトップなし）で足ります（モニタをつなぎたいなら通常版の 64-bit でも構いません）
  - 32-bit の OS では動きません（このソフトは aarch64 向け）。確認スクリプトが最初に検査します
  - 「Legacy」と書かれた Bookworm（Debian 12）ベースは選ばない: glibc が 2.36 のため、CI が作るビルド済みバイナリが起動できません（下の「glibc」の節）。Pi の上でビルドする分には動きます
  - SunFounder（PiCar-X のメーカー）も、Pi 5 と Trixie 64-bit での動作確認をフォーラムで回答しています。ただし同社のインストーラが Trixie で失敗した報告もあり、そのときの回避策として Bookworm が挙げられています。組み立ての節を見てください
  - Ubuntu などの他の OS は勧めません。SunFounder のソフトも Pi 5 の GPIO まわりも Raspberry Pi OS を前提にしています
- 書き込む前の設定（歯車、または「設定を編集する」）で、次を入れておくと、画面とキーボードなしで始められます
  - ホスト名（例: `sdv-pi`）、ユーザー名とパスワード
  - Wi-Fi（有線 LAN ならつなぐだけ）
  - **SSH を有効にする**
- SD カードを Pi に挿して電源を入れ、1〜2 分待つ

### 2. ログインして、道具を入れる
パソコンから（ホスト名とユーザー名は自分で付けたもの）:

```sh
ssh <ユーザー名>@sdv-pi.local
```

Pi の上で:

```sh
sudo apt update && sudo apt full-upgrade -y
sudo apt install -y git build-essential curl
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh     # Rust（既定のまま Enter）
. "$HOME/.cargo/env"
umask 022                                                          # 下の注を参照
git clone https://github.com/Hidenori24/SDV.git
cd SDV
```

- **`umask 022` を `git clone` の前に打ちます。** Debian 13（Trixie）では、ユーザー名と主グループ名が同じユーザー（cloud-init や Imager で作った普通のユーザー）がログインすると、umask が `0002` になり、作ったフォルダがグループから書き込めるようになります。FOTA と ECU のプロセス分離は、グループから書き込めるフォルダにある実行ファイルや状態を、改ざんの危険があるとして拒否するので、そのままだとテストが大量に落ちます（2026-12-01 の実機で確認しました。[作業ログ](pi_bringup_log.md)）。毎回打つのが面倒なら、`~/.bashrc` の最後に `umask 022` を足します
- 確認スクリプトは自分では `umask 022` で動きますが、**すでにグループから書き込めるフォルダ**は直せないので、`directory permissions` が FAIL になり、直し方（`chmod -R go-w <リポジトリ>`）を表示します

### 3. 確認スクリプトを実行する

```sh
tools/pi/bringup_check.sh
```

**sudo は付けません**（付けても動きますが、普通のユーザーで実行するのが実機の形に近い）。スクリプトがやることは次のとおりです。

1. **環境の報告**: 機種、OS、64-bit かどうか、glibc の版、メモリ、I2C / GPIO のデバイスの有無
2. **ビルド**: `sdv-fota` と `sdv-picarx`（初回は依存のダウンロードとコンパイルで時間がかかります。所要時間は未計測）
3. **テスト**: 4 つの crate のテストを Pi の上で実行します。**`sdv-picarx` の結合テスト（プロセスを起動して 10 ms の周期の期限を見るもの）は、CI ではエミュレーションのためコンパイルしかしておらず、本物の aarch64 で動かすのはここが初めて**です
4. **FOTA のドライラン**: 一時ディレクトリの中だけで、署名 → 導入 → 試験起動 → health OK で commit、改ざんしたパッケージの拒否、ダウングレードの拒否、health 不合格でロールバック、を通します
5. **デバイスの一覧**（`sdv-picarx-discover`）: I2C と GPIO を読むだけで、ピンには触れません

**やらないこと**: システムに何も入れません（`/etc`・`/var`・systemd に触れない）。書くのはリポジトリの `target/` と、一時ディレクトリ 1 つだけです。GPIO の線や I2C のデバイスに書き込まず、**アクチュエータは一切動かしません**。ドライランで作る署名鍵は使い捨てのテスト用で、一時ディレクトリの中にしかありません。

最後に、こういう一覧が出ます（下は x86-64 の Linux で実行した例）。

```
== summary  (unknown (not a Raspberry Pi, or no device tree), Ubuntu 24.04.5 LTS, 20beff8)
  INFO     0s  not a Pi (x86_64): the checks still run, but this is not the real target
  PASS     0s  build sdv-fota
  PASS     7s  build sdv-picarx
  PASS     5s  test sdv-sec
  PASS     7s  test sdv-core
  PASS     6s  test sdv-fota
  PASS    12s  test sdv-picarx
  PASS     2s  FOTA dry run
  PASS     0s  sdv-picarx-discover
total: 39s, logs: /tmp/sdv-bringup.sRTsYC/logs
RESULT: OK
```

- `tools/pi/bringup_check.sh --quick` は、テストを飛ばしてビルドと FOTA のドライランだけを行います（2 回目以降の確認用）
- **`== summary` から下を、そのまま貼って教えてください。** `FAIL` があれば、表示されたログのファイルも見ます。実機で初めて見つかる不具合（[#174](https://github.com/Hidenori24/SDV/issues/174) のようなアーキテクチャ依存のもの）が出る可能性は十分あります。それを見つけるのがこの段階の目的です

### うまくいかないとき
| 症状 | 原因と対処 |
|---|---|
| `64-bit aarch64 system` が FAIL | 32-bit の OS が入っています。64-bit の OS を書き込み直してください |
| `toolchain` が FAIL | `cargo` か C コンパイラがありません。上の「道具を入れる」をやり直してください（`. "$HOME/.cargo/env"` を忘れていないか） |
| ビルドの途中で止まる・Pi が固まる | メモリ不足の可能性があります（メモリの少ない機種）。`CARGO_BUILD_JOBS=2 tools/pi/bringup_check.sh` で並列数を減らしてください |
| `directory permissions` が FAIL | グループから書き込めるフォルダがあります（Trixie の umask `0002` で `git clone` したときなど）。表示されたとおり `chmod -R go-w <リポジトリ>` を実行して、もう一度動かします |
| テストが `UnsafeStatePath` / `UnsafeWorkerExecutable` で落ちる | 上と同じ原因です。`umask` が `0002` なら、`umask 022` と `chmod -R go-w <リポジトリ>` をしてから、もう一度動かします |
| `test sdv-picarx` が FAIL | 期限に間に合わなかった可能性があります（実機でしか分からない情報です）。もう一度実行して、毎回同じテストが落ちるかを教えてください |
| `i2c devices: (none ...)` | I2C が無効です。車体をつなぐ前に `sudo raspi-config nonint do_i2c 0`（または `sudo raspi-config` → Interface Options → I2C）で有効にします。段階 0 では不要です |

## CI が作るバイナリを使う場合の注意（glibc）
GitHub Actions の `aarch64` ジョブは、ビルド済みのバイナリ（成果物 `sdv-aarch64-binaries`）を保存しています。ただし **glibc 2.39 以上の OS でしか起動できません**（[#187](https://github.com/Hidenori24/SDV/issues/187)）。Debian 13（trixie）系の Raspberry Pi OS は 2.41 なので動く見込み、Debian 12（bookworm）系は 2.36 なので起動できない見込みです（どちらも実機では未確認）。確認スクリプトが glibc の版と、使えるかどうかを表示します。**Pi の上でビルドする（この手順）場合は関係ありません。**

## PiCar-X の組み立て（SunFounder のソフトを使う）

組み立ては [SunFounder の説明書](https://docs.sunfounder.com/projects/picar-x-v20/ja/latest/index.html) に従います。**このプロジェクトのソフト（`sdv-picarx`）には、組み立て用のサーボの 0° 合わせや、メーカーのサンプルに当たる機能はありません。** この段階は SunFounder のソフト（robot-hat など）を使います。

- **SD カードを分けるのがいちばんきれいです**: SunFounder 用の SD と、このプロジェクト用の SD。SunFounder のインストーラは Python のパッケージや音声の設定（`i2samp.sh`）をシステムに入れるためです。同じ SD に両方入れても構いませんが、**両方を同時に動かさない**（どちらも Robot HAT の同じ I2C デバイスに書きます）
- SunFounder のソフトは**決められた順番で入れます**（robot-hat → vilib → picar-x）。順番やブランチ名（`-b 2.5.x` など）は版によって変わるので、**入れる時点の説明書を見てください**。Trixie でインストーラが失敗したら、まず説明書とフォーラムで最新の手順を確かめます
- 説明書のとおり、**サーボのアームを付ける前に 0° 合わせ**をします
- 組み立てたら、**タイヤを浮かせて** SunFounder のサンプル（較正のスクリプトなど）でモーターとサーボが動くことを確かめます。ここで動けば、ハードと配線は正常です。段階 2 でうまく動かないとき、原因をこのプロジェクトのソフトに絞れます
- このとき、**ステアの中立がどの値か、モーターがどちら向きに回るか**をメモしておくと、段階 2 の較正の参考になります（ただし値の単位や基準は SunFounder のソフトとこのプロジェクトで同じとは限らないので、段階 2 であらためて測ります）
- 電源: 段階 0 では Pi 5 用の USB-C 電源を使います。車体のバッテリーから Pi に給電する場合の扱いは、SunFounder の説明書に従ってください

## 次の段階（予告）

### 段階 1: FOTA の管理下で車両アプリを起動する（モーターなし）
- FOTA の状態とイメージは `/var/lib/sdv-fota` に置き、**OS とは別のファイルシステム**であることを起動時に確かめます（データボリュームが無いときに、OS の領域へ黙って書かないため）。systemd の mount ユニットは **ラベル `SDV_FOTA` の ext4** を探します
- いちばん簡単なのは **USB メモリを 1 本、ラベル `SDV_FOTA` の ext4 にする**方法です（SD カードのパーティションを切り直さなくて済みます）。SD カードに空きパーティションを作る方法もありますが、Raspberry Pi OS は初回起動時にルート領域を SD カードいっぱいに広げるので、後から縮める手間がかかります
- **フォーマットは中身を消します。** `lsblk` で対象のデバイスを必ず確かめてから行います。手順は [fota-pi5-operations.md](../design/fota-pi5-operations.md) の「Allocate the SDV data volume」以降です
- 署名鍵（seed）は Pi に置きません。パッケージの署名は別のパソコンで行い、Pi には公開鍵だけを置きます

#### USB メモリをフォーマットせずに試す（ファイルをループデバイスにする）
置き場所の形だけを先に用意するなら、本物のデバイスは要りません。**SD の中に 1 GiB のファイルを作り、それを ext4（ラベル `SDV_FOTA`）にして、ループデバイスとしてつなぎます。** OS とは別のファイルシステムになるので、FOTA の「別のファイルシステムか」の確認も、mount ユニットもそのまま使えます。消えるのはこのファイルの中身だけです。

```sh
umask 022
cd ~/SDV
sudo fallocate -l 1G /srv/sdv-fota.img
sudo mkfs.ext4 -q -L SDV_FOTA /srv/sdv-fota.img         # ファイルをフォーマットする（デバイスではない）
sudo losetup -f --show /srv/sdv-fota.img                # /dev/loop0 などが表示される
sudo udevadm settle                                     # ラベルの名前ができるのを待つ
ls -l /dev/disk/by-label/SDV_FOTA                       # ../../loop0 のように、ループデバイスを指していること
sudo install -d -o root -g root -m 0755 /var/lib/sdv-fota
sudo install -m 0644 'deploy/systemd/var-lib-sdv\x2dfota.mount' /etc/systemd/system/
sudo install -m 0644 deploy/systemd/sdv-fota-loop.service /etc/systemd/system/   # 再起動のあとにつなぎ直す
sudo systemctl daemon-reload
sudo systemctl enable sdv-fota-loop.service
sudo systemctl enable --now 'var-lib-sdv\x2dfota.mount'
findmnt --mountpoint /var/lib/sdv-fota                  # SOURCE が /dev/loop0 なら完了
```

- `losetup` のつなぎは、**再起動すると外れます**。`sdv-fota-loop.service` が起動のたびにつなぎ直します（`/srv/sdv-fota.img` が無ければ何もしません。`tools/pi/fota_provision.sh` も入れます）。このユニットが無いと mount ユニットが失敗して、FOTA の道具とサービスは止まったままになります（空のフォルダに黙って書かないための作り）。手で直すときは `sudo losetup -f /srv/sdv-fota.img`、`sudo udevadm settle`、`sudo systemctl start 'var-lib-sdv\x2dfota.mount'` です
- 2026-12-08 の実機では、再起動のあとに `fota_provision.sh` が「/var/lib/sdv-fota is not mounted」で止まりました。上のユニットはそのために入れています
- 2026-12-01 の実機では、`losetup` の直後の `ls` は `No such file or directory` でした（ラベルの名前ができる前に見たため）。それでも mount ユニットは少し待ってからマウントでき、`findmnt` は `/dev/loop1` を示しました。`udevadm settle` はそのために入れています
- 本番の形（USB メモリや SD のパーティション）に移るときは、ファイルの中身を移すのではなく、[fota-pi5-operations.md](../design/fota-pi5-operations.md) の手順で最初から作り直します
- この先の「最初のイメージを入れる」（`sdv-fota init` と systemd のサービス）は、fota-pi5-operations.md の「Provision the first image」以降です

### 段階 2a: 出力ゼロで、車両アプリを実機で通しで動かす（較正の前）
較正の前に、出力が無効の設定（`pi5.disabled.example.json`）のまま、車両アプリ（`sdv-picarx`）を実機で動かします。I2C で Robot HAT に PWM 0 を書き、GPIO の方向の線を取り、10 ms の周期を回し、ヘルスチェックが ready になるところまでを確かめます。

- 駆動の出力は 0 です（`max_forward_power` と `maximum_duty` が 0）。**ただし、ステアのサーボは中立の位置へ動くことがあります**（未確認）。念のため、タイヤを浮かせて始めます
- 車両の状態を送るプロセス（[#161](https://github.com/Hidenori24/SDV/issues/161)）はまだ無いので、代わりに `tools/pi/hold_input.py` を使います。E-Stop をかけたまま、「止まっている」という状態を 20 ms ごとに送るだけのものです。**状態は測っていません。** 駆動できる設定では使わないでください

```sh
umask 022                                    # 新しくログインするたびに必要（~/.bashrc に書いておくと楽）
sudo apt install -y i2c-tools
i2cdetect -y 1                               # 14 が出れば Robot HAT（設定の robot_hat_address の 20 = 0x14）

cd ~/SDV
cp rust/sdv-picarx/config/pi5.disabled.example.json ~/picarx.json
sed -i 's|/dev/gpiochipN|/dev/gpiochip0|' ~/picarx.json   # Pi 5 の RP1。sdv-picarx-discover で確かめた値
```

tmux で 3 つの窓を使います（`Ctrl+b` → `c` で新しい窓、`Ctrl+b` → 番号で切り替え）。

```sh
# 窓 1: 車両アプリ。最初の入力が届くまで待つ
rust/sdv-picarx/target/debug/sdv-picarx --config ~/picarx.json
# 窓 2: 入力（止まっている状態を送り続ける）
python3 tools/pi/hold_input.py
# 窓 3: ヘルスチェック。成功しても何も表示しない（終了コード 0）ので、echo で結果を出す
rust/sdv-picarx/target/debug/sdv-picarx-health --socket /tmp/sdv-picarx-health.sock && echo READY || echo NOT_READY
```

- 終わるときは、窓 2 を `Ctrl+C` で止めます。入力が古くなるので、車両アプリはモーターを止める指令を出します。そのあと窓 1 を `Ctrl+C` で止めます
- 窓 2 を止めたあとで、窓 1 に入力が古いというエラーが出ることを見ておくと、フェイルセーフの確認にもなります

### 段階 2: 車体をつなぐ（ここから先は車が動く）
- 最初は**タイヤを浮かせる**。すぐ電源を切れるようにしておく
- `sdv-picarx-discover` で I2C のデバイスと GPIO のチップ名・ライン番号を確かめ、設定ファイル（`rust/sdv-picarx/config/pi5.disabled.example.json` が出発点。出力が無効の設定）に書く
- モーターの極性、PWM の最小・最大、ステアの中立と左右の端を測って較正する（[#160](https://github.com/Hidenori24/SDV/issues/160)）。手順と道具は [tools/pi/calib/README.md](../../tools/pi/calib/README.md)
- 車両の状態（速度など）を供給する入力ピアが必要です（[#161](https://github.com/Hidenori24/SDV/issues/161)。まだありません）
- **Pi が止まったとき、Robot HAT が最後の PWM を出し続ける**可能性があります。ソフトのフェイルセーフだけに頼らず、電源を切れる手段を用意します
