# f2filer - Dual-Pane File Manager

プロジェクト概要、技術スタック、アーキテクチャ、キーバインド、設定については [README.md](README.md) を参照。

## Development Workflow

**重要: Bashコマンドに `cd` を付けないこと。** ワーキングディレクトリは常に `F:\dev\f2filer` に設定済み。

```bash
# ビルド
cargo build

# 実行
cargo run

# プロセスが残っている場合（PowerShell推奨）
powershell -Command "Stop-Process -Name f2filer -Force -ErrorAction SilentlyContinue"
cargo build
```

Note: bash上で `taskkill /F /IM f2filer.exe` はワーキングディレクトリが `F:/` の場合パース失敗するため、PowerShellの `Stop-Process` を使用する。
Note: MSYS2 bash環境から `make` を実行すると `link.exe` が `C:\WINDOWS` にtmpファイルを書けず失敗する。リリースビルドは `cargo build --release` を直接実行すること。

### Linux (NixOS)

```bash
direnv exec . cargo build            # cargo test / cargo clippy も同様
nix build                            # パッケージ（サンドボックス内で cargo test も走る）
```

- `direnv exec` の nixpkgs は OS の版（`.envrc`）。素の `nix develop` は `flake.lock` の版なので、混ぜるとビルドし直しになる
- devShell の `target/debug/f2filer` は `LD_LIBRARY_PATH`（devShell が設定）に依存する。devShell 外で動かすなら `nix build` の `result/bin/f2filer`（RUNPATH 付き）を使う
- ゴミ箱を使うテスト（`delete_to_trash`、Undo/Redo など）は `file_ops::tests::with_isolated_trash` で書く（テストバイナリの子プロセスで `XDG_DATA_HOME` を一時ディレクトリに向けて実行するので、そのまま `cargo test` してもユーザーのゴミ箱を汚さない）。マウントが要るテストは `file_ops::tests::run_in_mount_namespace`（`unshare -rm`。使えない Nix サンドボックスではスキップ）。念のため `cargo test` 自体も `XDG_DATA_HOME=$(mktemp -d)` で実行してよい
- **GUI の動作確認はユーザーのデスクトップ・設定・クリップボードを触らない隔離環境で行う**: `XDG_CONFIG_HOME`/`XDG_DATA_HOME` を一時ディレクトリに向け、X11 は `Xvfb` + `xdotool`/`xclip`/`import`、Wayland は独自の `XDG_RUNTIME_DIR` で `WLR_BACKENDS=headless WLR_RENDERER=pixman sway`（`xwayland disable`）+ `wtype`/`wl-paste`/`grim`。`wtype` はプロセスごとに仮想キーボードとキーマップを作り直すため起動直後のキーが約半数落ちる——**一連のキーは1つの `wtype` プロセスにまとめる**（`-P a -s 100 -p a -s 900 ...`）。落ちたキーをアプリのバグと誤認しないこと
- ヘッドレス sway（`WLR_LIBINPUT_NO_DEVICES=1`）にはポインタデバイスが無く、seat に pointer capability が立たないためクライアントは `wl_pointer` を持たない。この状態では `swaymsg seat seat0 cursor press/move` を送っても**アプリにはマウスイベントが一切届かない**（ドラッグやクリックの検証が「何も起きない」になる）。マウス操作の検証には仮想ポインタ（`zwlr_virtual_pointer_v1`）を作って保持し続けるクライアントを動かし、そこから `motion_absolute`/`button` を送る（`wlrctl` は押下と解放が一体の click しかできずドラッグに使えない）。D&D のドロップ先には `foot sh -c 'cat > out'`（ドロップされたパスをシェルクォートして入力する）が使える
- **Windows 関連の検証（ビルド・テスト・動作確認）は Windows 実機で行う。** Linux 上で Wine やクロスコンパイル（`x86_64-pc-windows-gnu`）による検証はしない（サブエージェントにもさせない）。`#[cfg(windows)]` のコードを変更したら、どの経路を変えたかを報告して Windows 側での確認を依頼する
- `git add -N` したファイルがあると `git stash` が途中で失敗する。ベースラインとの比較は `git archive HEAD | tar -x -C <tmp>` で取り出して行う

## Design Decisions
- コピー/移動/削除はSpaceで選択したファイルのみ対象（カーソル位置のファイルは対象外）
- コピー/移動先に同名ファイルがある場合は上書き確認ダイアログを表示
- コピー/移動の一括処理では、選択内の同名の項目（再帰検索の結果など別フォルダ由来）が互いを置き換えない: `keyboard::start_transfer` が重複名（`file_ops::duplicate_name`。Windows は大文字小文字を区別しない）を事前に拒否し、バッチ側でも `BatchOutputs` が同じバッチで作ったエントリへの上書きを項目ごとに拒否する（unix では dev/ino も照合）。上書き確認は既存のエントリに対するもので、前の項目を置き換えると移動では元ファイルが失われる
- レイアウトは `ui.columns(2, ...)` を使用（`ui.horizontal` + `ui.vertical` は高さが正しく配分されない）。`ui.columns` の子 UI は同じ `ui.id()` を持つので、パネル内のウィジェット ID はパネルごとに salt する（`panel_id.with(...)`。左右で衝突すると片方のクリックがもう片方にも効きうる。debug ビルドでは赤い警告が出る）
- `-` でパネルの左右分割と上下分割を切り替える（`Config::stacked_panels`、全タブ共通）。上下は `stacked_panes`（`ui.columns` と同じく2つの子 UI を渡す）。ドロップ先のパネルの判定は画面の中央ではなく、最後に描いた2枚目のパネルの位置（`F2App::second_pane`）で行う（タブバーやログがあると上下の境界は画面の中央にない）
- パーミッション/所有者の列（`x`、Linux のみ）は `F2App::attributes` が Some の間だけ全パネルに表示し、保存しない。`FileItem::attrs` は一覧の lstat の結果をそのまま持つ（追加の I/O なし。解決済みのリンクはサイズと同じくリンク先のもの）。uid/gid の名前は表示を始めるたびに `/etc/passwd`・`/etc/group` をバックグラウンドで読み、届くまでは番号を出す。列の配置は `panel::Columns` でヘッダーと行が共有し、名前の幅が足りなければ日付、次にサイズの列を隠す（`ui.columns` の子はクリップされないので、はみ出すと隣のパネルに重なる）。パーミッションの変更はフォルダの mtime を変えないので、2 秒ごとのサイズ監視で一緒に比較する（フォルダとリンクは対象外で、Ctrl+R で更新）
- ファイルリストのカラムは `allocate_ui_with_layout` で配置制御（`add_sized` は中央揃えになるため使わない）
- 長いファイル名は中央省略で表示（`truncate_middle_px` 関数）。文字幅は `ui.fonts()` でグリフ幅を実測して動的に計算（プロポーショナルフォント対応）
- フィルターにフォーカス中はキーボードショートカットを無効化（`filter_has_focus` フラグ）
- フィルター入力中はマッチするファイルにカーソル自動移動（`..` はスキップ）
- フィルターのEnter検出は `response.lost_focus()` を使用（egui の singleline TextEdit は Enter で自動的にフォーカスを手放すため `has_focus()` は使えない）
- `?`キー・`:`キーの検出はテキストイベント (`egui::Event::Text`) を使用（`key_pressed` は Shift 組み合わせで不安定）
- フィルターの照合は `name_filter.rs`（再帰検索と共通）。`*`/`?` を含むときだけ glob、それ以外は部分一致。`/` を含まない glob はファイル名だけ、含む glob は検索ルートからの相対パス全体と照合する。`[ ]` はファイル名に多いので文字として扱う。glob は自前で `regex` に変換する——globset はバイト単位で照合するので `?` が日本語の1文字に一致せず、大文字小文字の同一視も ASCII だけになる
- ランダムソート（`s` `r`）の順序は `SortKey::Random` のシードとファイル名のハッシュで決める。一覧は自動リフレッシュ・リンク解決・検索結果の到着のたびに並べ直されるので、その都度乱数で並べると勝手に順序が変わる。シードは保存しない（起動ごと・再帰検索ごとに新しい順）
- `FilePanel::selected` は `entries` の位置なので、`entries` を並べ替えるときは `resort` か `update_entries_keeping_cursor` を通す（並べ替えだけすると別のファイルが選択され、削除・移動の対象になる）
- ドライブ選択はドライブレターキーで直接選択
- ドライブ切替時は前回そのドライブで最後にいたディレクトリを復元
- 画像プレビューは反対パネルに表示し、カーソル移動に追従
- 画像の読み込みはバックグラウンドスレッドで非同期実行（`Arc<Mutex<Option<DecodedImage>>>`）
- 画像キャッシュはLRU方式（最大20エントリ）、`wanted_path` で古い読み込み結果の表示を防止
- GIF・WebP のアニメーションは全フレームを先にデコードしない（531 フレームの 960x540 で 1.1GB、デバッグビルドではデコードに 40 秒）。ローダーは先頭フレームだけデコードして2枚目があれば `animated` を立て、キャッシュは1枚分のテクスチャだけ持つ。表示時に `image_viewer::Player` のスレッドがファイルを読み直してフレームを順にデコードし、1枠のスロット経由で渡す（UI が取り出すまで次を出さない＝画面に無いプレビューは止まって待つ。デコードが遅れたら飛ばさずそこから続ける）。`ImagePreview` を drop すると止まる。フォルダの自動リフレッシュで `update_preview` が呼ばれても表示中の同じファイル（`preview_source`）なら作り直さない。WebP は `has_animation()` を確認してから `into_frames`（静止画で呼ぶと image-webp の assert でパニックする）
- フォントはデフォルトで Windows 標準の日本語フォント（Meiryo → Yu Gothic → MS Gothic の順で検索）を読み込み、egui 組み込みフォントをフォールバックとして使用。`config.json` の `font_path` でカスタムフォントを指定可能（`Ctrl+,` の設定画面からシステムフォント一覧を選択）。優先順位: カスタムフォント → 日本語システムフォント → egui 組み込みフォント
- 長いファイル名・パスはピクセルベースの中央省略で表示（`truncate_middle_px` 関数）。フォント毎のグリフ幅を `ui.fonts(|f| f.glyph_width(&font_id, c))` で実測し、プロポーショナルフォントでも正確に省略位置を計算
- カラムヘッダー（Name, Ext, Size, Date）はデータ行と同じ親UIスコープで `painter().text()` により描画（`ui.horizontal()` 内で描画すると座標空間が異なり位置がずれる）
- 日付カラム幅は固定値ではなく、実際のフォントで "0000-00-00 00:00" を `layout_no_wrap` でレンダリングして動的に計算
- フォントサイズは `Alt++`/`Alt+-` キーで動的に変更可能（8〜40pt、デフォルト16pt）。`apply_font_size()` で Small/Body/Monospace/Button/Heading を比率で一括設定
- ウィンドウ位置・サイズは毎フレーム `viewport().outer_rect` / `inner_rect` で追跡し、config保存時に永続化
- 登録ディレクトリはカスタムショートカットキー付き（デフォルト: ディレクトリ名の先頭文字）
- 音声プレビュー（WAV/OGG/AIFF）は再生（rodio ストリーミング）と波形読み込み（バックグラウンドスレッド）を分離して即時再生
- WAV の波形読み込み・無音検出は hound で高速処理。OGG/AIFF は rodio::Decoder でサンプルをデコードして処理
- 音声再生時は先頭の無音部分を自動スキップ（閾値 0.01）
- WAV ヘッダーのパラメータ（`channels`, `sample_rate`, `bits_per_sample`）は算術演算前にバリデーション。不正値（0、範囲外）は `None` を返してプレビュースキップ
- 再帰検索（`Alt+f`）はフィルターと統合。BFS でバックグラウンド走査し 500 件ごとにストリーミングで UI に反映（上限 100,000 件）。走査中もフィルタリング・ブラウズ可能。パスバーにカーソル位置のフルパスを表示。Enter でファイルの親ディレクトリに移動しカーソルを合わせる。検索中の `Alt+f` は入力文字と結果を残したままフィルターへ戻るだけ（終了は Esc のみ）
- ファイルリストのカラムは `ui.painter().text()` で直接ピクセル位置に描画（レイアウトシステムをバイパス）
- WSL ディストリビューションは `wsl.exe --list --quiet`（UTF-16LE）で検出しドライブ一覧に `WSL:distro` として統合（`read_dir` は UNC サーバー名に非対応）
- UNC パスの識別は `std::path::Prefix::UNC` を使用し、WSL 固有ではなく汎用的に処理
- ネットワーク上のファイル削除はゴミ箱が使えないため `fs::remove_file` / `fs::remove_dir_all` にフォールバック。判定は `file_ops::is_network_path()` が唯一の情報源（削除の実処理・確認ダイアログの文言・undo履歴の記録がここで一致していないと破綻する）。UNC は `Prefix::UNC` / `Prefix::VerbatimUNC`、マップされたネットワークドライブ（`Z:` 等）は `Prefix::Disk` / `Prefix::VerbatimDisk` から `GetDriveTypeW` で `DRIVE_REMOTE` を判定する。**`starts_with(r"\\")` の文字列判定を使ってはいけない**——マップドライブを取りこぼし、逆に `canonicalize()` が返す `\\?\C:\...`（ローカル）を誤検出する
- `trash::delete` はネットワーク上のパスでは絶対に成功しない。内部で `canonicalize()` してから先頭4文字 `\\?\` のみを剥がすため、`\\?\UNC\server\share\...` が相対パス扱いの `UNC\server\share\...` になり `0x80070002` で失敗する。マップドライブも `canonicalize()` で UNC に解決されるため同じ経路に落ちる
- 復元できない削除は undo 履歴に積まない: `delete_to_trash` はネットワーク上の削除（完全削除）と、Linux で別ファイルシステムのホームのゴミ箱へコピーで送った削除（trash の復元は rename なので EXDEV で失敗する）に `Trashed::Unrestorable` を返し、`dialog_handler.rs` はそれらを `unrestorable_paths` として履歴から外す。`UndoHistory::undo` は失敗した操作をスタックに戻す実装なので、復元不能な削除を積むとそれ以降すべての undo がその1件に閉じ込められる。履歴から外したことは隠さない（Linux では項目ごとのログとステータスバーで「Undo では戻せない、ゴミ箱から復元する」と出す。黙っていると次の Undo が無関係な古い操作を戻す）
- Delete の Undo（Linux）は `trash::os_limited::list()` を使わず、`file_ops::list_trash_holding` で削除した項目が入りうるゴミ箱（ホームと、その項目があったマウント）の記録だけを読む。`list()` は全マウントを調べるので、電源を切った NAS の autofs マウントがあるだけで UI が固まる
- Delete の Undo は、ゴミ箱に見つからない項目（空にされた・完全削除された・ゴミ箱のあるドライブが今マウントされていない）を飛ばして残りを復元し、件数を表示する。元のパスに何かあっても「前回の試行で戻った」とは推測しない（新しい別のファイルかもしれず、Redo がそれをゴミ箱へ送る）。代わりに操作自体を絞り込む: 成功時は実際に戻した項目だけに、失敗時（名前の衝突など）はまだゴミ箱にある項目だけにして積み戻す（`UndoError::Retry`）。1件も見つからなければ積み戻さず捨てる（`UndoError::Gone`。積み戻すと必ず失敗し、古い Undo がすべて詰まる）。Copy の Undo はコピーされたシンボリックリンクをゴミ箱に入れず unlink する（データを持たず Redo で作り直せる）。f2filer が作ったフォルダ（コピー・展開）は元の読み取り専用モードを持つので、書き込み可にしてからゴミ箱へ送る。権限不足で失敗した Undo は積み戻さず捨てる（管理者権限で作られたエントリ等。再試行しても成功せず、古い Undo が詰まる）。**Redo は上書きしない**: Undo の後に移動先にあるものはこの操作のものではない（ユーザーが新しく作ったファイル、または前回失敗した Redo が残した完成済みのコピー。後者を移動元の残骸で置き換えると残りが失われる）
- `GetDriveTypeW` はドライブレターのルート（`"X:\"`、末尾のバックスラッシュ必須）でのみ呼ぶこと。この形なら切断中でもマウントテーブルのキャッシュから数マイクロ秒で返るが、UNC パスを渡すと1秒以上ブロックしうる（UIスレッド禁止事項）
- UNC share root（`\\server\share`）からの上方ナビゲーションは Rust の `Path::parent()` が `None` を返すことで自然に防止される
- ディレクトリ読み込み (`read_directory`) はバックグラウンドスレッドで非同期実行し、読み込み中はスピナーを表示。generation カウンタで古い結果を破棄
- **UIスレッドで `path.exists()` や `fs::metadata()` など I/O ブロッキング呼び出しを行わないこと。** HDD/ネットワーク/WSL ドライブでは数秒かかる場合がある。`navigate_to_with_resolver` でパス解決も含めてバックグラウンドで実行する
- ディレクトリの自動リフレッシュは `fs::metadata().modified()` の mtime ポーリング（2秒間隔）で実現。カーソル位置・選択状態はファイル名で復元。2秒ごとのサイズ監視はシンボリックリンクを辿らない
- UI スレッドのディレクトリ一覧（`read_directory`）は lstat のみでシンボリックリンクを辿らない（リンク先が応答しないマウントだと stat が戻らず UI が固まる）。リンク先の種類・サイズはバックグラウンド（`file_item::LinkLookups`）で解決して反映する（ナビゲーション時は最大 200ms だけ待つ）。`FileItem::from_path` はリンクを辿るので UI スレッドで使わない。**リンクは1本ずつ独立に調べる**（同時 8 本。250ms 以上戻らない lookup は止まったものとして数えず次を始める）——直列だと止まった1本の後ろの健全なディレクトリへのリンクがファイル扱いのまま残り、Enter が xdg-open に渡る。調査中のリンク（`in_flight`）は二重に調べない。`FileItem::resolved` はリンク先が未確認のリンクだけ false で、`keep_link_targets` は解決済みだけを引き継ぐ（未解決は次の refresh で調べ直す）。未解決のリンクで Enter したらディレクトリかどうかを `spawn_ui_task` で判定し（`UiMessage::OpenLink`）、カーソルがまだそのリンク上にあり、ダイアログが開いていなければ移動/オープンする（新規ファイル/フォルダのダイアログは確定時のパネルのフォルダに作るため）
- テキスト/アーカイブ/音声/動画プレビューの読み込みはバックグラウンド（`app.rs` の `PreviewLoad` を `poll_preview_load` で毎フレーム回収。画像は `ImageCache`）。`update_preview` はファイルを読まない（リンク先や表示中フォルダのマウントが応答しないと UI が止まる）。300ms（`PREVIEW_STALE_AFTER`）以内はそれまでの表示を残し、過ぎたら "Loading…" を出す（`shows_preview_pane`。毎回ヘッダを出すとプレビューの無いファイル間の移動でちらつく）。未解決のリンクはプレビューしない。表示中のプレビューは `preview_source`（パス + mtime）で識別し、プレイヤーを止めたら忘れる（動画は `stop_media` で消えるので、忘れないとタブを戻っても表示されない）。音声は Decoder のオープンと先頭の無音のスキップまで `audio_viewer::probe` でバックグラウンドで行う（rodio の `skip_duration` はスキップ分をその場でデコードする）。テストでは `open_audio_output` は None を返す（ユーザーのサウンドデバイスを開かない）
- 外部から自プロセスがフォアグラウンドになると `focus.rs` の `EVENT_SYSTEM_FOREGROUND` フックで検出し、`update()` でZ順序を更新する（winit が視覚的なZ順序を反映しない問題への対処）。ただし「マウスホバーでフォーカス（アクティブウィンドウ追跡）かつ前面に移動しない」設定の場合はユーザー意図を尊重して持ち上げない。判定は `should_raise_on_foreground()`（`SPI_GETACTIVEWINDOWTRACKING` が有効なら `SPI_GETACTIVEWNDTRKZORDER` を参照）で行う。設定取得失敗時は安全側で従来動作（持ち上げる）にフォールバック。
- 外向きD&D（`drag_drop::start_drag` → `DoDragDrop`）はマウスをキャプチャするが、キャプチャできるのはフォアグラウンド**スレッド**のみ（MSDN: "Only the foreground window can capture the mouse"）。フォーカス追従（前面に移動しない）設定ではドラッグ開始時に自ウィンドウがフォアグラウンドでない場合があり、その状態だとキャプチャに失敗してドラッグできない。対策として `DoDragDrop` 直前に `ensure_foreground()` で自ウィンドウを `SetForegroundWindow` し、`GetForegroundWindow()` のスレッドIDが自スレッドと一致するか**事後確認**する。`SetForegroundWindow` はフォアグラウンドロック（他プロセスが直前に入力を受けていた等）で黙って失敗するため、不一致なら `AttachThreadInput` で現フォアグラウンドスレッドに入力キューを一時接続して再試行する。HWND はフックが記録したものではなく `eframe::Frame` の raw window handle から取る（`drag_drop::window_hwnd()`）——フックは winit 補助ウィンドウがフォアグラウンドになった場合そちらを記録してしまう。`DoDragDrop` が 100ms 未満で戻った場合はユーザー操作ではありえないので開始失敗と判断し、hr・経過時間・フォアグラウンド状態をステータスバーに赤字で出す（再現時の診断用）。ホバー時ではなくドラッグ開始（明示操作）時のみ持ち上げるため、前面に移動しない設定の意図は維持される
- winit は画面 `(0,0)` に無題・可視の補助ウィンドウ `"Winit Thread Event Target"`（リサイズ中の WM_PAINT 受信用）を生成する。マウスホバーでフォーカス環境で外部から `WinActivate "ahk_exe f2filer.exe"` するとこの**無題ウィンドウを掴むことがあり**、OS がアクティブ化先ウィンドウ中心へカーソルを移すため、カーソルが画面左上 `(8,8)` へ飛ぶ。**f2filer 側でこの補助ウィンドウを `SW_HIDE`/移動して潰してはいけない**——`WinWait` が掴んだ直後に消えて `WinActivate` が `"Target window not found"` で破綻する。正しい対処は AHK 側でタイトル名指し（`WinWait "f2filer ahk_exe f2filer.exe"`）でメイン（class `Window Class`, title `f2filer`）を掴ませること。カーソルがアクティブ化先へ移るのは OS の正しい挙動なので f2filer 側の修正は不要
- ディレクトリ毎のカーソル位置は `cursor_history` でファイル名ベースで保存し、再訪・再起動時に復元。`cursor_dirty` で変更追跡し、両パネル間の上書きを防止。`loading_old_name` は上方向移動時のみ設定
- タブ機能は `TabState` 構造体に左右パネル＋プレビュー状態をグループ化。`F2App` は `Vec<TabState>` + `active_tab: usize` を持ち、`active_panel()` / `inactive_panel()` はアクティブタブ経由で委譲。タブバーは2つ以上のタブがあるときのみ `TopBottomPanel::top("tab_bar")` で表示。タブ切替時は前タブの音声/動画プレビューを停止。Config の `tabs: Vec<TabConfig>` で永続化し、空なら `last_left_dir`/`last_right_dir` でフォールバック（後方互換）
- キーバインドは `keybind.rs` で一元管理。`Action` enum と `KeyBinding` (キー+修飾キー) の組み合わせで定義。`KeyBindings::defaults()` でハードコードされたデフォルトを定義し、`config.json` の `keybindings_override` で部分上書きが可能。`is_action_pressed(action, &InputState)` で統一的にキー判定。ダイアログ固有キー（y/n、ドライブレター等）は対象外でハードコードのまま
- Settings ダイアログはタブ式（Font / Keybindings）。`SettingsSection` enum で切替。Keybindings タブではアクション一覧を表示し、Enter で選択→キー入力でバインド変更。競合検出・確認ダイアログ付き。`d` キーでデフォルトに戻す
- egui Window のスクロールは `.vscroll(true)` を Window 自体に設定するのが最も安定。内側に独自 ScrollArea を配置すると、スクロール位置の永続化やサイズ計算で問題が起きやすい
- egui の `key_pressed()` はイベントを消費しないため、同一フレームで複数箇所が true を返す。サブモードで Escape を処理する場合は `input_mut(|i| i.consume_key(...))` を使い、外側のダイアログ閉じ処理にイベントが伝播しないようにする
- 確認ダイアログは、開いたフレームとキーのオートリピートでは y/Space/n/Esc/Enter を受け付けない（バックグラウンドの結果で開いたダイアログを同じフレームのキー入力が確認してしまい、上書き等が見えないまま実行されるのを防ぐ）。単キーで動くメッセージ・ドライブ選択・登録ディレクトリ・履歴のダイアログも同じ（`DialogKeys`。初回描画は `DialogState::on_screen` で判定）: キー処理（`handle_keyboard`）は `show_dialogs` より前に走るので、ダイアログを開いたキーが同じフレームでダイアログにも届く（`g` で開いた登録ディレクトリが G に登録したディレクトリへ即座に飛ぶ、`p` とドライブ P: など。キーバインドは変更できるので、開くキーと選ぶキーは常に衝突しうる）。決定・閉じるキーはオートリピートも無視し、カーソル移動（j/k・矢印）だけリピートを受け付ける。ダイアログ表示中に届いたバックグラウンドのメッセージ（プロパティ等）は `queue_message` で溜め、ダイアログが閉じてから表示する（重ねると下のダイアログのキーを奪い、入力が失われる）
- プログレス（コピー/移動等）の Esc 一括キャンセルは `update()` 末尾で走るグローバルハンドラ。ダイアログ/コマンドモード/フィルタが開いた状態の Esc は「そのUIを閉じる」意図なのでキャンセルを発火させない。判定は `escape_claimed_by_ui`（`dialog.is_open() || command_mode || filter_has_focus`）だが、これらは同フレーム内（`show_dialogs`・中央パネル描画）で false に変わるため、**`show_dialogs` の前でスナップショットを取る**こと。後段で読むと既に閉じられており漏れる（`p` でドライブダイアログ→Esc でコピーごと消えるバグの原因だった）
- egui ダイアログのサイズ制御: `constrain(true)` は位置とサイズ両方を制限する。`default_width`/`default_height` は初回表示時のみ適用（以降は egui が記憶）。`set_min_width` はリサイズの下限を強制するため `default_width` を使う。スクロールが必要なダイアログは Window の `.vscroll(true)` に統一し、内側 ScrollArea は使わない
- ステータスバーのメッセージは `set_status()` / `set_status_error()` で設定。エラーメッセージは赤太字（`Color32::from_rgb(255, 80, 80)`）で表示。`status_message` フィールドに直接代入しないこと
- プレビューのサイズ制限: テキスト 1MB (`MAX_PREVIEW_BYTES`)、アーカイブ 10,000件 (`MAX_ARCHIVE_ENTRIES`)、音声スキャン 5秒、画像 200MB (`MAX_IMAGE_FILE_SIZE`)
- 2段階解凍: `.tar.gz`/`.tar.xz` に対して `u` → 外側の圧縮のみ解除（`.tar` 生成）、`Alt+U` → 一括展開。出力ファイル名の計算は `file_ops::stream_decompress_output_name()` に一元化。圧縮形式は拡張子ではなく先頭のマジックで判定する（`file_ops::open_tar_stream`、プレビューと共通）——ブラウザが `Content-Encoding: gzip` を解いて保存すると、`.tar.gz` という名前の無圧縮 tar になる。どのマジックにも一致しないときだけ拡張子で決める（壊れたファイルを tar として通さない）
- Config のデシリアライズ後に `sanitize()` でバリデーション。`font_size`（8〜40、有限値）、ウィンドウサイズ（100以上、有限値）、座標（有限値）を検証し、不正値は `None` にリセット
- ファイルリストとカラムヘッダーの文字は `paint_row_text()` で**ベースライン基準**（行の中心線から 0.35em 下）に配置する。`Align2::*_CENTER` はフォントの行ボックスを中央に置くだけで、アセント/ディセントが偏ったフォント（IBM Plex Sans JP は行ボックス 2em・ベースラインが上から 0.88em）では文字が半行上にずれ先頭行が欠ける。Linux のフォントは fontconfig 次第なので任意のフォントで成り立つ配置にする（Meiryo では従来位置と 0.5px 以内）

### Linux 対応
- プラットフォーム分岐: Windows のシェル連携は `shell.rs`、Linux は `shell_unix.rs`（非 Windows で `mod shell` としてマウント）。XDG Base Directory は `xdg.rs`。片方にしかない概念（Explorer のコンテキストメニュー等）は呼び出し側で cfg 分岐し、Linux ではステータスバーに理由を出す
- **UIスレッドで待つ可能性のある Linux 側の処理（クリップボード、プログラム起動、プロパティ取得）は `F2App::spawn_ui_task` でバックグラウンド実行し、結果を `UiMessage` で UI スレッドに返す**（`drain_ui_messages`）。ペーストは `UiMessage::PasteFiles` で戻してから `keyboard::start_transfer` を呼ぶ
- コピー/移動（`c`/`m`）・クリップボードのペースト・外部からのドロップはすべて `keyboard::start_transfer` を通す（同一フォルダへの転送の早期拒否、上書き確認を一元化）
- ファイルのクリップボードは arboard（`wayland-data-control` 有効）で `text/uri-list`。Wayland では data-control プロトコル、未対応の compositor（GNOME）や X11 では X11 経由。**arboard のハンドルはプロセス全体で1つ保持する**（X11 では最後のハンドルを drop するとセレクションが消える）。arboard は書き込み時に各パスを `canonicalize()` し、解決できないパス（リンク切れ）を**黙って捨てる**ため、公開件数を自前で数えて報告する。読み込みは改行 `\n` でしか分割しないので CRLF の `\r` を剥がす。arboard は公開時にパスを canonicalize するため、そのままでは自分でのペーストでもリンクがリンク先に化ける。そこで Wayland（data-control）では wl-clipboard-rs の `copy_multi` で `text/uri-list`（canonicalize 済み、他アプリ向け）と独自 MIME `application/x-f2filer-file-list`（選択したままのパス: リンクはリンクのまま、非 UTF-8 名も保つ）を公開し、ペーストは独自 MIME があればそれを使う。X11 は arboard が独自ターゲットを追加できないので、記録した元のパスを返すのは X-Resource（x11rb の `res`）で CLIPBOARD 所有者の PID が自プロセスだと読み取りの前後で確認できたときだけ。**f2filer のコピーかどうかはクリップボード自身で判定し、リストの内容の一致では判定しない**（他アプリが同じファイルや空に読めるリストをコピーしたときに古い記録を返してしまう）。Wayland のペーストは wl-clipboard-rs で `text/uri-list` を生のバイト列として読む（arboard は非 UTF-8 名を黙って捨てる）。X11 は arboard 経由のままで、他アプリがコピーした非 UTF-8 名は読めない（それだけのリストはエラーで報告）。読み込みはクリップボードのロックを持たずに行い 10 秒でタイムアウト（応答しない所有者で以降のコピー/ペーストが全部止まらないように）、書き込みはパス解決の前にロックを取る（直後の Ctrl+V に追い越されない）
- egui-winit は Linux で Ctrl+C/Ctrl+V を `Event::Copy`/`Event::Paste` に変換し Key イベントを出さない。しかも **Paste はクリップボードにテキストがある時しか出ない**（ファイルだけの時は何も来ない）。`ClipboardKeys::observe` を毎フレーム呼び、Paste イベント、または「押下を見ていない V の解放 + Ctrl」でペーストを検出する
- Linux でファイルを開くのは `shell::open_detached`（`open::commands` を順に試し、`spawn_detached` で起動して別スレッドで回収する。`open::that_detached` は中間の子を wait しないので開くたびにゾンビが残り、`open::that` は niri 等で起動したアプリの終了まで UI をブロックする）。「テキストエディタで開く」は `text/plain` の既定アプリの desktop entry を自前で解釈して起動（`Hidden=true` や `TryExec` が見つからないエントリは次の候補へ。Exec のファイル用フィールドコードは、引数全体または引用部分全体がコードならパスをそのまま渡す（`"%f"`、`--file="%f"`）。POSIX シェルの `-c` のコードの中ならパスをコードに埋め込まず位置パラメータとして渡す。それ以外で引用符の中に他の文字と一緒にあるもの（`xterm -e "vim %f"` 等）はどうクォートしても安全にならないので拒否し、次の候補へ進む。シェルのコードが eval 等で位置パラメータを再解釈する場合は防げない）
- ファイル操作の Linux 安全策（`file_ops.rs`）: 走査は `walk_kind`（lstat）でシンボリックリンクを辿らない。コピーはリンクをリンクとして再作成し、FIFO/ソケット/デバイスはトップレベルなら拒否・フォルダ内ならスキップ。リンクを作れないコピー先（FAT/exFAT は symlink() に EPERM を返す）ではフォルダ内のリンクをスキップしてエラー表示し、EPERM は `Unsupported` に変換する（権限不足と誤認して無意味な管理者再試行を出さない）。**別ファイルシステムへの移動の copy フォールバックは何もスキップせず拒否**（スキップした物は移動元と一緒に消えるため。`CopyRun::lenient`）。上書きは既存エントリを先に消さない: コピーは隣の未使用名（`.f2filer-<pid>-<n>.tmp`）に作り、完成してから `replace_entry` で既存エントリを rename で退避→新しい方を rename で配置→退避分を削除。失敗・キャンセル時は一時コピーを消して既存エントリを戻すので、「旧版も新版も無い」状態にならない（rename はリンク自体を動かすので既存のリンク経由でも書き込まない）。失敗したコピーは自分が作った途中のツリーを消す（不完全なコピーを残さない。管理者権限での再試行が途中のフォルダを「既存」と見なして成功を失敗と報告しないため）。コピーのフォルダはコピー元の読み取り専用モードを持つので、自分が作った/置き換えるツリーの削除は `remove_owned` で書き込み可にしてから行う。同一エントリ判定は unix で dev/ino、Windows で canonicalize。自分のサブツリーへのコピー/移動と、コピー元を含むフォルダへの上書き（`a/x/x` を `a` へ）は拒否。この包含判定で canonicalize できない場合、unix では拒否、Windows（ImDisk の RAM ディスク等は canonicalize 非対応）では絶対パスの字句比較にフォールバック（`lexically_within`: 大文字小文字を区別せず、`\\?\C:\` と `C:\` 等を同一視する。`Path` の比較は Windows でも大文字小文字を区別する）。新規ファイルは `create_new`。移動の copy+delete フォールバックは unix では `ErrorKind::CrossesDevices` のときのみ（Windows は従来通り全エラーで）。別ファイルシステムへの上書き移動も既存エントリを元の名前に戻したまま隣の一時名へコピーし、完成してから入れ替えて移動元を消す（中断されても実名が途中のコピーにならない）。コピーの前に移動元を丸ごと消せるか確認する（`ensure_tree_removable`）——コピー後に消せないと移動元が半端に消え、そこで出る管理者権限での再試行が完成したコピーを移動元の残骸で置き換えてしまう。コピー後の削除の失敗は権限エラーとして報告しない（再試行させない）。そのため上書きには新旧両方が入る容量が要り、容量不足のエラーにはその旨を付記する
- フォルダを削除・上書きする前に `/proc/self/mounts` を確認し、そのフォルダ以下にマウントポイントがあれば拒否する（`ensure_no_mounts_within`: 上書き・完全削除・別ファイルシステムへの移動の移動元。`check_trash_route` の `mount_inside`: ゴミ箱）。`remove_dir_all` はマウントを越えて中身を消し、sshfs/rclone ならサーバー上のファイルを消してから最後に EBUSY で失敗する。st_dev の比較ではなくマウント表を使う（同じファイルシステムのバインドマウントも検出するため）。マウント表は**バイト列として解析する**（`read_mount_dirs`。カーネルは空白・タブ・改行・バックスラッシュ以外を生のバイトで出すので、`read_to_string` だと UTF-8 でないマウントが1つあるだけで全部が読めなくなる）
- アーカイブ展開: tar のディレクトリエントリは最後にまとめて適用し、適用前に lstat で実ディレクトリか確認する（tar crate の `unpack_in` は親しか検証せず、ディレクトリの chmod はリンクを辿るため、同じアーカイブ内のシンボリックリンク経由で外部のディレクトリのモードを変えられる）。末尾が `/` の古い形式の通常ファイルエントリもディレクトリとして扱う。ZIP の unix モードは種類ビットが通常ファイルのときだけ復元（リンクのエントリに 0777 を付けない）。gzip は複数メンバーに対応しつつ、完全なメンバーの後に続くデータはすべてゼロ（テープのゼロ埋め等）の場合のみ終端として扱い、それ以外（壊れた後続メンバー、末尾のゴミ）はエラーにする（GNU gzip と同じ線引き。終端扱いにすると欠けた出力を成功と報告する。`MultiGzDecoder` はゼロ埋めでエラーになるので使わない）。展開時のモード復元は umask を超えない（tar crate も fchmod も umask を無視し、zip は Windows 由来のエントリに 0664 を捏造する）: tar は展開先に作って消すプローブフォルダのモードから umask を求めて `Archive::set_mask` に渡し、zip は `create_new` が付けたモードから逆算する（umask(2) はプロセス全体に効くので使わない）。canonicalize できない Windows のボリュームでは字句的な配置にフォールバックし、既存のリンク/ジャンクションを経由するエントリは拒否する
- Linux の完全削除は上書き消去せず unlink のみ（CoW・SSD では上書きしても旧データが残る、ENOSPC で失敗しうる、ハードリンク先の内容を破壊する）。シンボリックリンクは常にリンク自体を削除
- trash（5.4）は Linux でボリューム毎のゴミ箱が使えないとホームのゴミ箱にフォールバックし、別ファイルシステムならコピー→削除する。このコピーはトップレベルのシンボリックリンクを辿り（フォルダへのリンクは名前衝突と誤認して無限ループし、プレースホルダを作り続ける）、FIFO で止まり、復元は rename なので EXDEV で失敗する。そこで `check_trash_route` がこの経路を予測し、リンク・特殊ファイル（とそれを含むフォルダ）は拒否して完全削除を案内、それ以外は削除するが undo に積まない（trash 5.4.0 の `freedesktop.rs` の内部ロジックを写しているので、trash を更新したら再確認する）。フォルダを別の親へ rename するにはそのフォルダ自身への書き込み権限が要る（`..` を書き換えるため）。trash は volume ゴミ箱への rename が PermissionDenied で失敗するとホームのゴミ箱へフォールバックするので、`ensure_removable` が書き込めないフォルダを trash の前に拒否する。別ファイルシステム経路では、コピーが読めない項目やコピー後に消せない項目（中身があるのに W+X の無いフォルダ）も拒否する（記録の無いコピーが残るため）。ゴミ箱のフォルダ内での削除は拒否（もう一度ゴミ箱に入れると元の `.trashinfo` が孤立し、元の場所が失われる）。そこでの完全削除（管理者権限での削除も含む）は対応する `info/<name>.trashinfo` も消す（`remove_trash_records`）。それでも失敗した `PermissionDenied` は `IoError(PermissionDenied)` に変換して管理者権限での再試行を出す。trash は**親ディレクトリだけ canonicalize して元パスを記録する**ので、Undo の復元は元パスと「canonicalize した親 + ファイル名」の両方で照合する
- 管理者権限での再試行（Linux）は `cp`/`mv`/`rm` を `pkexec`（setuid でない環境では exit 127）→ `run0` の順で実行。pkexec は PATH をリセットするのでコマンドは絶対パスで渡す。成否はコマンドの終了コードではなく**操作後のファイルシステムの状態**で判定する（`finish_elevated`）。管理者権限での削除は完全削除になるため確認ダイアログでそう明示する。コピー/移動は上書きの有無にかかわらず root の sh スクリプト `ROOT_TRANSFER_SCRIPT` で行う（パスは引数で渡しスクリプトに埋め込まない）: 移動先に一度だけ `cd -P` して以降は名前で操作し、各項目を隣の root 専用一時フォルダの中で完成させてから（コピーは `cp -R -P`、移動は常に `mv`）既存を一時フォルダへ rename で退避→新しい方を `mv -n -T` で配置→旧エントリを `rm -rf --one-file-system` で削除する。どの段階で失敗しても元に戻し、消しきれなかったものの場所をエラーに出す。マウントポイントは rename が EBUSY で失敗するのでそのまま残る。**root と本人以外が変更できるフォルダ（他人の所有、またはグループ/他者が書き込み可で sticky でない）を通る操作は root で行わない**（そのフォルダの所有者は root の一時フォルダをリンクにすり替えて任意の場所に書かせられる。inotify で毎回競争に勝てることを確認済み）。Rust 側の `private_dir`/`private_entry` が物理パスを / からたどって検査し、root には物理パスを渡す。移動元がマウントポイントであるか中に含む場合は root に渡さない（mv は別ファイルシステムへの移動でマウント先の中身をコピーしてから消す。ユーザー権限の移動も同じ確認をするが、権限エラーがその確認より先に出て管理者権限での再試行に来ることがある）。成否の判定は、コピーなら移動先が別のエントリ（unix で dev/ino が変化）になったか、移動なら移動元が消えて移動先があるか（mv は別ファイルシステムへの上書きで旧エントリを先に消すので ext4/XFS では inode 番号が再利用されうる）。エントリの ID が取れない Windows では、既存の移動先はコマンドが成功した場合のみ数える（UAC のキャンセルで手つかずのファイルを undo 履歴に積むと、Undo でそれをゴミ箱に送ってしまう）
- ドライブ一覧（Linux）は `/proc/self/mounts` からストレージ/ネットワークのマウントポイントを抽出（システム領域・ドットディレクトリ配下・squashfs/overlay/autofs は除外）し、先頭に `/` と `~`。パスの所属ドライブは最長一致（`drive_of`）
- フォント（Linux）は fontconfig が `sans-serif:lang=ja` に選んだフェイス（`fc-match -a` の先頭）を、対応言語に `ja` が含まれる場合のみ使用（CJK フォントが無いと Latin フォントが返る）。このフォントは UI 全体に使われるので fontconfig の選択を変えない。例外は可変フォントで、epaint は軸の座標を設定できずデフォルトのインスタンスで描画する（Noto Sans CJK VF は Thin）。選ばれたのが可変フォントなら、同じファミリーの静的フェイス→既知のパスの静的フォント→可変フォント自身の順にする（日本語を含むだけの別のフォント＝Unifont や等幅端末フォントを代わりに使ってはいけない）。`.ttc` の face index も渡す。fontconfig の `%{index}` は上位 16 ビットに可変フォントの名前付きインスタンス番号を持つので `& 0xFFFF` で face 番号にする（Noto Sans CJK の VF 版で起動時に panic していた）。epaint は読めないフォントで panic するため、候補は ab_glyph で検証してから渡す。設定画面のフォント一覧は `fc-list`
- Wayland ではウィンドウ位置を取得できず `inner_rect` も来ないため、サイズは `viewport_rect()` から保存する。winit の Wayland 実装には外部からの D&D 受け入れ（ドロップ先）がないので `F2FILER_X11=1` で X11（XWayland）バックエンドを選べる（`WAYLAND_DISPLAY` を消す方式は起動する子プロセスに漏れるので使わない）
- Wayland の外向き D&D（`wayland_drag.rs`）: winit にはドラッグ元 API がなく、`wl_data_device.start_drag` に必要なボタン押下の serial も winit の内部に閉じている。そこで winit の `wl_display` に `Backend::from_foreign_display` で**同じ接続上の2つ目のクライアント**として乗り、自前の `wl_seat`/`wl_pointer`/`wl_data_device` を専用 EventQueue に bind する（compositor はクライアントの全 `wl_pointer` に同じイベントを送るので押下 serial を自分で得られる）。ドラッグの起点 surface は winit の `wl_surface` を `ObjectId::from_ptr` で包んで渡す。専用キューは**専用スレッド**で処理し、libwayland の複数リーダー方式（`prepare_read` → `poll` → `read`）で winit（と Mesa の EGL）と並行にソケットを読む。UI フレームから処理してはいけない——ドラッグ中に f2filer が隠れる（別ワークスペースへ移る）と UI スレッドはフレームコールバック待ちの eglSwapBuffers で止まり、ドロップ先の `send` 要求に応えられずドロップが黙って失われる（sway で再現。niri は隠れたウィンドウにも 1 秒ごとにフレームコールバックを送るので遅延で済む）。prepare_read している間は他のリーダーが read で待つので、すぐ poll して read か cancel（guard の drop）する。ポインタの leave でボタン状態を捨てる（compositor がボタンを持っていったので解放は届かない。残すと後の右ボタン・タッチのドラッグが古い serial で `start_drag` し、compositor が黙って無視したまま終わらない）。受け手が作るパイプは O_NONBLOCK のことがある（wlroots の XWayland 橋渡し）ので書き込み前に外す（外さないと 64KiB で途切れる）。compositor がポインタを取ると winit は `PointerGone` しか出さず、egui はボタンが押されたままと解釈して次のポインタ移動でドラッグを再開してしまうので、`raw_input_hook` でボタン解放を注入する。渡す操作は常にコピー（`DndAction::Copy`）で、ドロップ後に f2filer が元ファイルを消すことはない（コピーで元フォルダは変わらないのでパネルの再読込もしない＝選択を保つ）。X11 は未対応でステータスバーに `Ctrl+C`/`Ctrl+V` を案内する。ドラッグ中の見た目は自前で出す（Wayland のドラッグは compositor がカーソルを既定に戻すだけで何も表示しないので、始まっていないように見える）: ファイル名（複数なら件数）のラベルを `drag_icon.rs` が UI のフォント（egui の `definitions()` の Proportional のフォールバック列）で描き、`wl_shm` のバッファにしてドラッグアイコンにする（バッファスケールは画面スケールの切り上げ、`start_drag` の後に attach/offset/commit。niri はアイコンの surface の commit からしか offset を読まない）。カーソルは cursor-shape-v1 で、ドロップ先が受け取る（`wl_data_source.action` が copy）間だけ copy、それ以外は default にする。**no-drop にしてはいけない**——ドラッグを隙間（下にウィンドウが無い場所）で終えると enter するクライアントがおらず、ドラッグ元が最後に設定したカーソルがそのまま残る（smithay はグラブ終了後のドラッグ元のカーソル変更を受け付けないので戻せない。ネスト niri で確認済み）。smithay（niri）はドラッグ元クライアントのカーソル変更をグラブ中は serial を見ずに許可し、wlroots 等は無視して自前で描く。自前の `wl_pointer` には作成前の enter が届かない（smithay の `new_pointer` は enter を送らない）ので、enter の serial が無ければ押下の serial を使う。niri 上の X11 アプリ（xwayland-satellite 0.8.3 経由。例: プラグインのエディタ埋め込みのため X11 固定の daw_01）へのドロップは届かず `cancelled` になる——satellite が XDND を中継しない（バイナリに `Xdnd*` の atom が無い）ためで、f2filer のバグではない。Wayland の D&D の不具合は、まず `WAYLAND_DEBUG=client` のログで `start_drag`・`wl_data_source.action`・`cancelled`/`dnd_finished` の順を見て、どこで止まったかを切り分ける
- Nix パッケージは dlopen されるライブラリ（libGL, wayland, X11 等）を `patchelf --add-rpath` で RUNPATH に入れる。`LD_LIBRARY_PATH` のラッパーは f2filer が起動する全プログラムに漏れるため使わない。nixpkgs の Rust ビルドは zstd-sys にシステムの libzstd を要求するので `buildInputs` に `zstd` が必要

## Coding Principles

### ベストプラクティスを追求する
- 最新のベストプラクティスでの実装を行なう
- 各 crate は最新のバージョンを使用する。依存関係の更新時は API の破壊的変更に注意
- Rust Edition 2024 を使用。モダンな Rust イディオムを積極的に採用する:
  - `let-else`: `match ... { Ok(x) => x, Err(_) => return }` の代わりに `let Ok(x) = ... else { return };` を使用
  - `unsafe extern`: extern ブロックには `unsafe extern` を使用（Edition 2024 で必須）
  - `gen` は予約語のため変数名に使用しない
  - `?` 演算子: `Result`/`Option` の早期リターンには `match` より `?` を優先

### KISS (Keep It Simple, Stupid)
- 最小限の実装で目的を達成する
- 不要な抽象化やラッパーを作らない
- 1つの関数は1つの責務に集中する
- 過剰な設計より動くコードを優先する

### DRY (Don't Repeat Yourself)
- 共通処理は関数に抽出する（例: `copy_file_or_dir_inner` で通常コピーと上書きコピーを共通化）
- 定数やマジックナンバーは変数として定義する
- パターンが3回繰り返されたら抽象化を検討する

### 整合性の維持
- キーバインドは `keybind.rs` の `Action` enum と `defaults()` で一元管理。ヘルプテキストは `help_text()` で自動生成されるため手動更新は不要
- コメントにキー名を含む場合（例: `// Ctrl+.: toggle hidden`）、キー変更時にコメントも更新する
- フォントを変更したら「固定幅前提のコード」を全て洗い出す（固定ピクセル値、文字数ベースの省略、カラム幅計算など）。横幅だけでなく**縦方向**（行高、行ボックス中央揃え）もフォントのメトリクスに依存する。描画は性質の違う複数のフォント（行ボックスの大きい CJK フォント、Latin 専用フォント）で確認する

### Single Source of Truth（状態の一元管理）
- 同じデータを複数箇所に複製すると、一方の更新が他方の古い値で上書きされる。共有データは1箇所で管理するか、dirty tracking で変更箇所のみ永続化する
- 「この値は誰が所有し、誰が更新するか」を明確にしてから実装する

### 保存と復元のライフサイクル対称性
- 「いつ保存するか」と「いつ復元するか」は対で設計する。イベント駆動（ナビゲーション時）の保存だけでは、イベントなしで終了するケースを見落とす
- ライフサイクル境界（起動・終了）での保存・復元を必ず検討する

### 関数のスコープを設計意図に一致させる
- 「特定の条件でのみ有効な値」を常に設定すると、意図しないコンテキストで副作用が発生する。条件分岐で設定スコープを制約する
- センチネル値（`".."` など）を通常データと同じ経路で永続化しない。保存前にバリデーションを行う

### 外部 API の挙動を先に理解する
- ライブラリの API を組み合わせる前に、各 API の実際の挙動（ドキュメント・ソースコード）を調査する
- 推測で実装→失敗→修正のサイクルは、調査→実装より遅く、副作用で別の箇所を壊すリスクがある

### Security
- ユーザー入力のパスは必ず検証する
- ファイル削除はトラッシュ（ゴミ箱）経由で行う（`trash` crate）。UNC パスはゴミ箱非対応のため直接削除にフォールバックし、確認ダイアログで警告表示
- 破壊的操作（削除、上書き）は必ず確認ダイアログを表示する
- Windowsファイル属性の安全な読み取り
- パストラバーサル攻撃を防ぐ: TAR は明示的パスチェック（`is_absolute()` + `ParentDir`）、ZIP は `enclosed_name()` + `starts_with()` の二重防御
- `validate_name()` で Windows 予約デバイス名（CON, PRN, AUX, NUL, COM1-9, LPT1-9）を拒否

### 外部データの防御的バリデーション
- ファイルヘッダー、設定ファイル等の外部データは、算術演算（除算、ビットシフト、インデックス）に使う前に必ず値域を検証する
- ゼロ除算、整数オーバーフロー、シフト量超過はパニックに直結する。「正常なファイルではありえない値」でも、不正・破損ファイルでは発生する
- バリデーション失敗時は早期リターン（`return None` 等）で安全に処理をスキップする

### データ整合性の事後検証（Write-then-Verify）
- ファイラーにとってデータロストは致命的。ファイルを生成・変換する操作は、完了後に結果を検証する
- **圧縮**: アーカイブ作成後に再オープンし、エントリ数が 0 でないことを確認（`verify_zip_archive`）。検証失敗時は不完全なアーカイブを削除しエラー報告
- **原則**: 外部ライブラリがサイレントに失敗する可能性がある操作では、「書き込み→検証→成功報告」の順序を守る。検証前にユーザーに「成功」を伝えない
- **対象判断基準**: ユーザーが操作結果を信頼して元データを削除する可能性がある操作（圧縮、変換等）は検証必須。読み取り専用操作（プレビュー等）は対象外

### 再試行は「まだ何も変えていない失敗」にだけ提案する
- 管理者権限での再試行・Redo・失敗した Undo の積み戻しは、どれも「元の手順をもう一度実行する」。途中まで変更した後の失敗を同じエラー（PermissionDenied 等）で返すと、再試行が半端な状態に対して元の手順を走らせ、完成した結果を壊す（例: 別ディスクへの上書き移動で移動元の削除が途中で失敗 → 管理者権限での再試行が完成したコピーを移動元の残骸で置き換えた）
- 失敗しうる条件は変更の前に確認して、何も変えていない時点で失敗させる。変更後の失敗は再試行の対象にならない種別で、何がどこに残っているかを添えて報告する
- 再試行しても成功しない失敗（権限不足、対象がもう無い）は履歴に積み戻さない。積み戻すとそれより古い操作がすべて詰まる

## Debugging Methodology
- **実データから始める**: save/restore のバグでは、まず永続化されたデータ（config.json 等）を確認する。コードパスの理論的推論より、実際の状態の観察が速く正確
- **フルサイクルで検証する**: 個別の関数（save / restore）が正しくても、パイプライン全体（変更→保存→永続化→読込→復元）が壊れていれば無意味。端から端まで通して確認する
- **修正と検証を分離する**: バグを修正したら、ユーザーに確認させる前に自分で検証する。「もっともらしい修正」が実際の症状の原因とは限らない
- **動いている既存コードを先に参照する**: 同じアプリ内に類似機能がある場合、ライブラリのソースコードを深追いするより、自コードベース内の成功パターンとの差分比較が速く確実
- **応答しないマウント・root の競合は実際に再現する**: 応答しないマウントは `bindfs --no-allow-other SRC MNT` の daemon を `kill -STOP`（`timeout 3 stat -L` が 124 なら成功。終わったら必ず `kill -CONT` → `fusermount3 -u`）。マウントや複数 uid が要る実験は `unshare --map-root-user --mount`（`--map-auto` で uid を増やせる）の中で行い、root の TOCTOU は推論せず inotify のウォッチャーで実際に競争させる。trash の `os_limited::list()` は全マウントの `.Trash` を stat するので、応答しないマウントが1つでもあると止まる。アプリでは使わない
- **再現手段そのものを疑う**: 自動化した入力（合成キー入力、ヘッドレス環境等）で起きた異常は、まず注入手段を変えて同じ症状が出るか切り分ける。手段に依存する症状はアプリのバグではない（例: `wtype` をキーごとに起動するとキーが落ちるが、1プロセスにまとめると10/10通る）

## 振り返りワークフロー（コミット前に実施）

### 1. コードレビュー
コード変更が完了しビルドが通った後、コミット前に必ず全変更箇所をレビューする。
- 変更した全ファイルを読み、以下の観点でチェック:
  - **セキュリティ**: インジェクション（コマンド、SQL、パス）、未検証の外部入力、権限チェック漏れ
  - **正確性**: エッジケース（空リスト、特殊文字、境界値）、エラーハンドリングの漏れ
  - **DRY**: 重複コードが新たに発生していないか
  - **設計意図との整合**: CLAUDE.md の Design Decisions / Coding Principles に違反していないか
- 問題を発見したら修正してから再ビルド → 再レビュー
- レビュー結果をユーザーに報告し、指摘事項があればその内容と修正内容を伝える

### 2. 事実の確認
- 何を変更したか（ファイル・行数・影響範囲）
- 最初のアプローチで解決できたか、途中で方針転換したか

### 3. プロセスの反省
- 実データ（config.json、ログ等）を最初に確認したか？ コード推論に頼りすぎなかったか？
- フルサイクル（保存→永続化→読込→復元 等）で検証したか？ 個別関数の正しさだけで判断しなかったか？
- 修正後、ユーザーに渡す前に自分で動作確認したか？

### 4. 原則の抽出
- 個別の修正内容ではなく、根本的・汎用的な教訓があるか？
- 既存の Coding Principles に該当するものがあれば、そちらを強化する。新規原則は本当に汎用的な場合のみ追加

### 5. 記録の更新
- **CLAUDE.md**: 設計判断（Design Decisions）、原則（Coding Principles）、デバッグ手法（Debugging Methodology）
- **MEMORY.md**: ユーザーの好みや環境固有の注意点
- **settings.local.json**: 許可設定
- 既存の記録が古くなっていたら更新・削除する

## リファクタリングワークフロー

全体リファクタリングを行う際の標準手順。

### 1. 分析フェーズ
- コードベース全体を探索エージェントで並列調査（構造把握、アンチパターン検出、セキュリティ/パフォーマンス問題）
- 問題をカテゴリ別に分類: クリティカル（クラッシュリスク）、高（パフォーマンス）、中（DRY/品質）、低（保守性）

### 2. 計画フェーズ
- 問題をフェーズに分割し、依存関係順に並べる
- 各フェーズは独立してコミット可能な単位にする
- リスクと変更ファイル数を明記する

### 3. 実行フェーズ（フェーズごとに繰り返し）
- 各フェーズ完了後に `cargo build` + `cargo test` で検証
- テストが全件パスすることを確認してから次のフェーズへ
- プリイグジスティングなテストエラーは分離して対処（リファクタリングの変更と混同しない）

### 4. 検証ルール
- **Mutex 移行**: `parking_lot::Mutex` を使用。`.lock().unwrap()` → `.lock()`、`match lock() { Ok/Err }` パターンも置換対象
- **unwrap 排除**: 本番コードのみ対象（テストコードの `unwrap()` は許容）。`let-else` パターンを優先
- **ホットパス最適化**: 毎フレーム実行されるコードで `format!()` や `to_string()` を削減。事前計算してキャッシュ
- **DRY**: 重複関数の統合時は呼び出し元を全て更新。ヘルパー関数抽出時は既存の動作を変えない
- **大関数分割**: 各サブ関数は同じシグネチャパターンを維持（`-> DialogResult` 等）。ディスパッチャー関数はスリムに保つ
- **並列で行った修正は統合後に継ぎ目をレビューする**: 修正ごとの検証が通っていても、ある修正が別の修正の経路の前提を変えていることがある（ユーザー権限の移動の失敗の仕方 × 管理者権限での再試行のスクリプト、など）。統合後に「一方の出力が他方の入力になる箇所」を別途確認し、同じ補助関数を複数の修正が別々に作っていないかも見る

### 5. 完了条件
- `cargo build --release` が警告なし（dead_code 警告を除く）でパス
- `cargo test` が全件パス
- リリースビルドで手動動作確認
