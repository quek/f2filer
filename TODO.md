# TODO

## Windows 実機での確認

Linux 対応で共通コードを多く変更したため、Windows でも動作が変わりうる箇所。Linux 上では Windows の検証をしない方針（CLAUDE.md）なので、ここに挙げたものは Windows 実機で確認する。`#[cfg(windows)]` の変更箇所は Linux のビルドでは一度もコンパイルされていない（末尾の「コンパイルで注意する箇所」）。

### ビルド・テスト

- [ ] Rust 1.88 以上であること（共通コードで let-chains を使っている。trash 5.4.0 は 1.87 以上）。古ければ `rustup update`
- [ ] `cargo build --release` が警告なし（dead_code を除く）で通る
- [ ] `cargo test` が全件通る。Windows で新しく走るテスト:
  - `file_ops::tests::{recycle_bin_refusals_offer_elevation, lexical_within_compares_like_windows, copy_onto_itself_with_overwrite_keeps_source, copy_dir_into_own_subdir_is_refused, overwrite_onto_folder_holding_the_source_is_refused, overwrite_replaces_a_folder_instead_of_merging, same_named_sources_never_replace_each_other, archive_paths_must_stay_inside, gzip_*}`
  - `app::tests::cd_*`、`app::preview_tests::*`、`app::font_tests::*`
  - `dialog::tests::*`、`panel::tests::header_click_sorts_only_its_own_panel`、`file_item::tests::*link*`
- [ ] `undo_redo_create_dir` と `undo_redo_copy` は Windows では隔離されず実際のごみ箱を使う（`with_isolated_trash` が隔離するのは Linux だけ）。ごみ箱に `testdir` と `source.txt` が残るのは想定どおり。動画のテストは ffmpeg / ffprobe が PATH にないと skip される

### 削除・ゴミ箱（trash crate を 5.2.5 → 5.4.0 に更新）

- [ ] `d` でごみ箱に入り、Undo で元の場所に戻る（`restore_from_trash` を書き換えた。Windows にはこれを通るテストがない）
- [ ] ごみ箱を空にしてから Undo すると「… not found in the trash … removed from the undo history」が出て、次の Undo はそれより古い操作に進む。2件のうち1件だけごみ箱から消した場合は、残りが戻り「1 item(s) not found」と出る
- [ ] `C:\Program Files` 配下などを `d` すると「管理者権限が必要です」の再試行ダイアログが出る（`trash_error` が HRESULT 0x80270002 / 0x80270021 / 0x8027003F と 0x80070005 で判定）
- [ ] 他のプロセスが排他で開いているファイルを `d` すると、理由付きのエラーだけが出て、管理者ダイアログは出ない（0x80270027 は管理者再試行の対象外）
- [ ] 管理者権限での削除の確認文が「管理者として完全に削除しますか？（ゴミ箱は使われず、元に戻せません）」。成否は削除後に消えた件数で表示される
- [ ] ネットワークドライブ（UNC・マップドライブ）の削除が完全削除の確認付きで動き、Undo の履歴に載らない（判定元が `unrestorable_paths` に変わった）
- [ ] ジャンクションやシンボリックリンク（`mklink /J`、`mklink /D`）を含むフォルダを完全削除すると、リンクだけが消えてリンク先の中身は残る（HEAD はリンクを辿って中身まで上書き消去していた）。読み取り専用のファイルも消える

### コピー・移動・上書き（`file_ops.rs` のコピー/移動処理を全面的に変更）

- [ ] `c` と `m`、別ドライブへの移動（C: → D:）、それぞれの Undo / Redo。Undo の後に移動先へ同名のファイルを作ってから Redo すると、上書きせずにエラーになる（Redo は上書きしないように変更）
- [ ] 管理者権限でコピーしたファイルの Undo が権限不足で失敗すると、その操作は Undo 履歴から外れ（メッセージに「removed from the undo history」）、次の Undo はそれより古い操作に進む
- [ ] 上書き確認から上書きまで通す。終わった後、移動先に `.f2filer-<pid>-<n>.tmp` が残っていない。別ドライブへのフォルダの上書き移動（C: → D: の同名フォルダ）も同様
- [ ] フォルダの上書きは中身ごと置き換わる（マージしない）。読み取り専用の既存ファイルにも上書きコピーできる（HEAD は失敗して管理者再試行を出していた）
- [ ] 上書きコピーで、コピー元が読めないか排他ロック中（PowerShell で `[IO.File]::Open($p,'Open','Read','None')` を保持）のとき、エラーになり既存のコピー先が元のまま残る
- [ ] 上書き先のフォルダが使用中（cmd でその中に `cd` している）のとき、エラーになり、既存のフォルダも残り、一時名のファイルも残らない
- [ ] 空き容量が足りないドライブへの上書きは「新旧両方が入る容量が必要」という説明付きのエラーになり、既存のファイルは残る
- [ ] `a\x\x` を `a` へ上書きコピー・上書き移動すると拒否され、何も消えない
- [ ] フォルダを自分自身の中へコピー/移動すると拒否される
- [ ] 同じフォルダへのコピー（両パネルが同じフォルダで `c`、同じフォルダで Ctrl+C → Ctrl+V、同じフォルダへのドロップ）は「Skipped N item(s): source and destination are the same folder」になる（HEAD は上書き確認を出していた）
- [ ] 再帰検索の結果から、大文字小文字だけが違う同名（`a\Readme.md` と `b\README.md`）を選んでコピー・移動すると、選択全体が拒否される
- [ ] RAM ディスク（ImDisk 等）上でコピー・移動できる（`canonicalize` が使えないボリューム）。`:cd r:\WORK\proj\sub` のように大文字小文字を変えて入力したパスでも、`R:\work\proj` を自分自身の中へコピーすると拒否される
- [ ] 大きなフォルダのコピーを Esc でキャンセルすると、コピー先に途中までのフォルダが残らない
- [ ] 一部のファイルに権限がないフォルダをコピー → 管理者で再試行 → 成功と表示され、Undo 履歴に載る。管理者での移動は、コピー元が消えた項目だけが成功扱いになる
- [ ] 管理者権限での上書きコピーで UAC を「いいえ」にすると、Undo 履歴に何も載らない（以前は既存のファイルが「コピー済み」として載り、Undo でごみ箱に送られた）。「はい」なら載る
- [ ] Explorer から f2filer へのドロップ（コピー）。同名があれば上書き確認が出る

### 圧縮・解凍

- [ ] ZIP / TAR / `.tar.gz` / `.tar.xz` を `Alt+U` で展開でき、`u` で外側の圧縮だけ解除できる（TAR は `unpack_in` 経由に変わり、ディレクトリは最後にまとめて作る）
- [ ] 複数メンバーの `.gz`（`copy /b a.gz+b.gz c.gz`）と、末尾がゼロ埋めの `.tar.gz` を `u` で最後まで解除できる。末尾がゴミのときはエラーになり、途中までの `.tar` が残らない
- [ ] 既存のフォルダにもう一度展開すると、同名のファイルが置き換わる
- [ ] RAM ディスク上で ZIP と TAR を展開できる
- [ ] 数千エントリの ZIP の展開速度と、ネットワークドライブ上での展開（エントリごとに canonicalize するようになった）
- [ ] 圧縮と作成後の検証。排他ロック中のファイルを含めると、空のエントリを作らずにエラーになる。圧縮・解凍の Undo → Redo

### プレビュー（読み込みをバックグラウンドに移した）

- [ ] テキスト・アーカイブ・音声・動画・画像のプレビューが出る。j/k を速く押しても前のプレビューがちらつかず、読み込みが遅いときだけ「Loading…」が出る
- [ ] ネットワーク共有や切断中のマップドライブ上でカーソルを動かしても UI が固まらない
- [ ] 音声: ファイルから離れると止まり、戻ると最初から再生される（先頭の無音は飛ばす）。タブを切り替えると止まり、戻っても止まったまま。Play / Stop ボタンが効く
- [ ] 動画: タブを切り替えて戻ると再表示される。日本語ファイル名の動画が再生できる。ffmpeg がない環境でも固まらない

### 画面・操作

- [ ] ファイルリストとカラムヘッダーの文字の縦位置（ベースライン基準で配置するように変更）。Meiryo / Yu Gothic と設定画面で選んだ別フォントで、従来と同じ位置に見える
- [ ] 日本語の UI フォントが従来どおり Meiryo / Yu Gothic になる（候補を可変フォントでないか確かめてから選ぶように変更）
- [ ] カラムヘッダーをクリックすると、そのパネルだけがソートされる
- [ ] `:cd ..`、`:cd sub`、`:cd \Windows`（パネルのドライブが基準）、`:cd ..\..`（UNC 共有のルートより上に行かない）。その直後の親ディレクトリ移動（`h`）
- [ ] 確認ダイアログで `y` / Space が実行、`n` / Esc が閉じる。Space を押しっぱなしで選択している最中にダイアログが出ても実行されない
- [ ] 存在しないフォントや中身の壊れたフォントを指定していても、クラッシュせずに既定のフォントで起動する
- [ ] ジャンクションとディレクトリへのシンボリックリンクが `<DIR>` として表示され、Enter でパネル内に入れる（HEAD はファイル扱いで、Enter で Explorer が開いていた）
  - 確認場所: `C:\Users\<名前>`、`mklink /J` や `/D` で作ったリンク、`\\wsl$\<distro>\bin`
  - 隠しファイルを表示しない設定で、表示されるものが HEAD と変わらないこと
  - リフレッシュ直後のジャンクションで Enter → すぐに `N`（新規フォルダ）を開くと、「a dialog is open」と出てパネルは移動しない
- [ ] リンクの多いフォルダ（`\\wsl$\<distro>\etc\alternatives`）でも一覧の表示が遅れない
- [ ] 再帰検索がジャンクションの中に入らない
- [ ] パスのコピーとステータスバーのコピー（egui のクリップボード経由に変更）: 日本語のパスをメモ帳に貼り付けられる
- [ ] ヘルプ（`?`）のキーバインド説明が Windows 向けの文言のまま
- [ ] 外向きのドラッグ（Explorer へ）が従来どおり動く

### その他

- [ ] 設定の保存（`OpenOptions` で書き込むように変更）→ 終了 → 再起動で復元される
- [ ] ドライブ選択で前回いたディレクトリに戻る。そのディレクトリがもう無ければドライブのルートになる

### コンパイルで注意する箇所（Linux のビルドではコンパイルされない `#[cfg(windows)]` の変更）

読んだ範囲では明確なエラーは見つかっていない。ビルドが通らなかったときの手がかりとして:

- `app.rs` `resolve_drive_path_bg` と `elevated_op` の `entry_id` クロージャ（cfg 付きの末尾式）、Windows 版の `drive_of`
- `file_ops.rs` `is_within` の Windows フォールバックと `lexically_within`、`remove_symlink`（`FileTypeExt::is_symlink_dir`）、`trash_error`（`trash::Error::Os { code, .. }`）、`overwrite_file_contents` の新しいシグネチャ
- `file_item.rs` `is_hidden_file(&Metadata, …)`、`keyboard.rs` `detect_ctrl_cv`、`undo.rs` の `trash_recorded_path` / `still_in_trash` の Windows 版、`video_viewer.rs` `media_command` の `CommandExt` の import
- 依存関係: `arboard` は `cfg(not(windows))` に移した（Windows のコピーは egui のクリップボード）。Cargo.lock で trash が windows 0.62.2 と jiff を使うようになり、iana-time-zone の windows-core が 0.58.0 に変わっている

## Linux

### 未実装・制約

- [ ] niri 実機での外向きドラッグ: Nautilus / Dolphin / ブラウザ / ターミナルへのドロップ、Escape でのキャンセル（ヘッドレス sway では確認済み。sway はドラッグ中の Escape を無視するため、キャンセルは niri で確認する）
- [ ] Wayland でのドロップ受け入れ（他アプリ → f2filer）。winit にはないが、外向きドラッグ用に bind している `wl_data_device` で `text/uri-list` を受け取れば実装でき、`F2FILER_X11=1` が不要になる
- [ ] X11 での外向きドラッグ（XDND）。現在は未対応で、ステータスバーに `Ctrl+C` / `Ctrl+V` を案内している
- [ ] タッチでのドラッグ（`wl_touch` の down の serial で `start_drag` する。niri は対応している）。現在タッチのドラッグは何もしない
- [ ] 複数 seat の環境では最初の `wl_seat` だけを使う
- [ ] NixOS の既定（`noto-fonts-cjk-sans` の可変フォントだけ）では日本語が Thin（極細）で描画される。epaint が可変フォントの軸を設定できないため。静的版（`noto-fonts-cjk-sans-static` 等）が入っていればそちらを使う。直すにはフォントのインスタンス化が要る
- [ ] X11 では、他アプリがコピーした UTF-8 でない名前のファイルを貼り付けられない（arboard 経由のため。x11rb で `text/uri-list` を生で読めば直せる）。X-Resource が無い環境や Flatpak（PID 名前空間が違う）、`text/uri-list` だけを再提供するクリップボードマネージャーでは、f2filer 内でコピーしたリンクがリンク先として貼り付けられる
- [ ] 応答しないクリップボード所有者に対するペーストは 10 秒でタイムアウトするが、読み取りスレッドは所有者が応答するか終了するまで残る

### 安全性・データ保護の残り

- [ ] コピー/移動の実行中に `q` やウィンドウを閉じると確認なしに終了する（ワーカースレッドを待たない）。中断された上書きは隣の `.f2filer-<pid>-*.tmp` に途中のコピーを残す（既存のエントリは元の名前のまま）。起動時に pid が死んでいる一時名を片付けるか、終了時に確認する
- [ ] `u`（外側の圧縮の解除）の上書きは、確認後に既存の `.tar` を切り詰めてから書くので、途中でエラー（末尾のゴミ等）になると既存の `.tar` も失われる。一時名に書いて成功したら置き換えるようにする。上書き確認の `output_path.exists()` は UI スレッド
- [ ] `Alt+U` は `.tar.gz` / `.tar.xz` の最後のメンバーの CRC と末尾のデータを読まない（tar がゼロのブロックで止まるため）。GNU tar のように残りを読み切って検証する
- [ ] 管理者権限での操作の残る弱点: 同じ st_dev のバインドマウントは `rm --one-file-system` で止まらない。別ファイルシステムへの移動では mv が移動元の中のマウントもコピーしてから消す。コピーの移動元は root がパスで読む。グループ書き込み可の共有フォルダ（setgid のチームディレクトリ等）では管理者権限での再試行が拒否される
- [ ] 読み取り専用のサブフォルダを含む自分のフォルダの完全削除は、管理者権限を求める（`remove_owned` のように先に書き込み可にすれば不要）
- [ ] 一部の項目の Redo が失敗すると、Redo は上書きしないので、すでに戻した項目が「既にある」となり、その Redo は以後も失敗する（新しい操作で Redo の履歴が消えるまで）
- [ ] chattr +i / +a の項目は trash の volume ゴミ箱への rename が EPERM で失敗し、ホームのゴミ箱へのフォールバックを予測できない
- [ ] 管理者権限が必要な操作が終わったとき、その再試行ダイアログが開いている別の確認ダイアログを上書きする（上書きされた方は実行されずに消える。`handle_progress_finished`）

### UI スレッドの I/O・応答性

- [ ] Undo / Redo は UI スレッドで動く。Delete の Undo が呼ぶ `trash::os_limited::list()` は全マウントの `.Trash` を stat するので、応答しないマウントがあると UI が止まる。`spawn_ui_task` かバックグラウンドの操作に移す
- [ ] UI スレッドに残る I/O: 現在のディレクトリの `refresh()`（`read_directory`）、`update_dir_mtime` / `check_auto_refresh` の stat、`go_back` / `go_forward` の `exists()`
- [ ] 応答しないマウント上のファイルをプレビューモードで訪れるたび、また未解決のリンクで Enter するたびに、止まったスレッドが1つ残る。再生中にマウントが応答しなくなると、音声の出力デバイスや ffmpeg の終了待ちで UI が止まりうる
- [ ] 再帰検索のスレッドはリンクを辿るので、応答しないマウントへのリンクで検索が止まりうる（UI は止まらない）
- [ ] アーカイブのプレビュー（`archive_viewer.rs`）は gzip の最初のメンバーしか読まない（展開は複数メンバー対応済み）
- [ ] パネルの幅が狭いと Date カラムの文字が隣のパネルにはみ出す

### 上流

- [ ] trash crate（5.4.0、`src/freedesktop.rs`）への上流バグ報告。f2filer 側は `check_trash_route` で回避中で、trash を更新したら回避策の前提を再確認する
  - `move_items_no_replace` が `src.is_dir()`（リンクを辿る）で判定し、フォルダへのリンクを作成済みのプレースホルダに `copy_dir_all` して AlreadyExists になる
  - `move_to_trash` がコピーのエラーも含む AlreadyExists を名前衝突と誤認し、name.N で無限に再試行してプレースホルダを作り続ける
  - トップレベルの `fs::copy` がリンクを辿り（リンク先の中身をコピー）、FIFO で永久に止まる。`copy_dir_all` もフォルダ内の FIFO・デバイスを開く
  - コピーや削除に失敗すると `.trashinfo` を消した後にプレースホルダや途中のコピーが files/ に残る
  - ボリューム毎のゴミ箱の経路での PermissionDenied（項目自体の rename を含む）がすべてホームのゴミ箱へのフォールバックを引き起こす
  - `restore_all` が元の場所にプレースホルダを作ってから rename するため、別ファイルシステムでは EXDEV で失敗し、0 バイトのファイルが残ってその後の復元がすべて RestoreCollision になる
  - `get_mount_points` が UTF-8 でないマウントポイントで `to_str().unwrap()` により panic する
