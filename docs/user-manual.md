# MCP Agent Bridge ユーザーマニュアル

対象バージョンは `0.1.0` です。通常利用は第1章から始めてください。Codex CLI を使わずに接続を試したい場合は、任意の試験手順として第8章を使えます。 [モックモードで接続を試す](#8-モックモードで接続を試す)

## 1. 導入前の準備

1. GitHub の公開リポジトリで「Code」から HTTPS の URL をコピーします。Mac のターミナルで次のコマンドを実行し、URL の入力を求められたら貼り付けてください。

   ```bash
   printf "Repository URL: " && read -r repo_url &&
     git clone -- "$repo_url" mcp-agent-bridge &&
     cd mcp-agent-bridge && ls Cargo.toml Cargo.lock scripts/setup.sh && pwd -P
   ```

   3ファイルが表示されることを確認し、最後に表示された絶対パスを控えてください。ここが MCP Agent Bridge を clone したディレクトリです。以降、ビルドと `./scripts/setup.sh` のコマンドはここで実行してください。

2. [ソフトウェア要件](specification.md#22-ソフトウェア要件) で、対応する Mac と DB ロックに必要な macOS の機能を確認してください。モックモードだけを使う場合は、第8章の `preflight --mock` に進んでください。

   ```bash
   ./scripts/setup.sh preflight
   ```

   次は実行結果の例です。最後に「導入前確認に合格しました」と表示されたら、第2.1節に進んでください。

   ```text
   OK  macOS 27.2.1 (arm64)
   OK  Bash 3.2.57(1)-release
   OK  Node.js v26.14.0（npm 版に必要）
   OK  Codex CLI 0.174.0（版表示を確認）
   OK  rustc 1.99.1 (58cf8f9c3 2026-10-13)
   OK  cargo 1.99.1 (5f94df478 2026-08-27)
   OK  Rust 2024 Edition（オフラインで型検査）
   OK  C ツールチェーン（SDK ヘッダーの読み込みとリンク） Apple clang version 21.0.0 (clang-2100.4.1.1)
   導入前確認に合格しました。次はユーザーマニュアル第2.1節のビルドを行ってください。
   ```

   表示されるバージョンは環境によって変わります。`preflight` は基本的なビルド条件と CLI の版表示を確認します。CLOFORK の実行時可否は `preflight` の合格からは分からないため、起動・導入時に DB ロックのエラーが出たら運用マニュアルを参照してください。 [検査の範囲](specification.md#23-ビルド要件) · [起動・導入時のエラー](operations-manual.md#71-最初に確認すること)

> **要対応と表示された場合**
>
> 表示された項目を準備し、同じコマンドを再実行してください。PATH にない CLI は `--codex "/absolute/path/to/codex"`、npm 版で使う Node.js は `--node "/absolute/path/to/node"` で指定できます。指定した値は第3.1節でも使います。 [Rust と Cargo](https://rustup.rs/) · [C ツールチェーン](https://developer.apple.com/documentation/xcode/installing-the-command-line-tools/) · [Codex CLI](https://learn.chatgpt.com/docs/codex/cli#install-codex) · [Node.js](https://nodejs.org/en/download)

## 2. ビルドと配置

### 2.1 Bridge と導入支援プログラムをビルドする

本体と導入支援プログラムのビルドには Rust/Cargo 1.89 以降が必要です。`preflight` に合格したら、`rustc --version` と `cargo --version` で版を確認し、第1章で MCP Agent Bridge を clone したディレクトリでビルドしてください。通常利用とモックモードで同じ実行ファイルを使います。

```bash
cargo build --release --locked --manifest-path scripts/support/Cargo.toml \
  --target-dir target -p mcp-agent-bridge -p mcp-agent-bridge-setup
```

ビルドが正常終了したら、次のコマンドを実行してください。2つの実行ファイルが表示されたら、通常利用は第2.2節、モックモードは第8章の手順3へ進んでください。

```bash
test -x target/release/mcp-agent-bridge &&
  test -x target/release/mcp-agent-bridge-setup &&
  ls -l target/release/mcp-agent-bridge target/release/mcp-agent-bridge-setup
```

### 2.2 導入先に配置する

MCP Agent Bridge を clone したディレクトリ、作業先として登録する既存のディレクトリ（Workspace）、普段の Codex 設定と重ならない導入先を選んでください。他のユーザーが書き込めない既存の実ディレクトリの下に、未使用の名前を指定します。以下では `$HOME/mcp-agent-bridge-install` を例にします。場所を変える場合は、以降のコマンドでも実際の導入先を使ってください。

```bash
./scripts/setup.sh install --dest "$HOME/mcp-agent-bridge-install"
```

「配置しました:」「実行ファイル:」「設定ファイル:」に表示された3つの絶対パスを控えてください。設定の編集と第5章の登録で使います。配置時に確認するのはファイルの構成と実行ファイルのヘルプ表示までです。次の例では、導入先のパスを `/path/to/mcp-agent-bridge-install` と表記しています。 [配置確認の範囲](specification.md#23-ビルド要件)

```text
配置しました: /path/to/mcp-agent-bridge-install
実行ファイル: /path/to/mcp-agent-bridge-install/bin/mcp-agent-bridge
設定ファイル: /path/to/mcp-agent-bridge-install/config.toml
```

導入先と初回確認用の `workspaces/sandbox/` はスクリプトが作成します。配置が確認できたら第3章へ進んでください。

> **中断した場合**
>
> 同じコマンドを実行してください。「配置済みの導入先を確認しました:」に表示されるパスが導入先です。続く「実行ファイル:」「設定ファイル:」も再確認できます。導入先が別の用途で使われていたり、配置が完了していなかったりする場合は、その場所を残して未使用の名前で実行してください。ソース一式と導入支援プログラムは導入後の設定変更にも使います。 [保管と再ビルド](operations-manual.md#81-更新する前に)

## 3. Codex CLI と App Server 用スキーマを準備する

### 3.1 Codex CLI の起動経路と版を確認する

第2.2節の「設定ファイル:」に表示された絶対パスを `--config` に指定して、次のコマンドを実行してください。第1章で `--codex` や `--node` を指定した場合は、ここでも同じ指定を加えてください。

```bash
./scripts/setup.sh check-codex --config "$HOME/mcp-agent-bridge-install/config.toml"
```

「専用環境で Codex CLI を起動できました」と表示されたら、第2.2節の「設定ファイル:」に表示されたパスのファイルを開き、表示された値を次の表に従って転記してください。このファイルが、利用者が編集する Bridge の設定ファイルです。ソースにある `config/config.example.toml` は配置時に使われるひな形です。パスの大文字・小文字は表示に合わせてください。 [通常利用向け設定例](../config/config.example.toml)

| 表示項目 | 設定先 |
| --- | --- |
| `executable` | `[codex]` の `executable` |
| `version` | `[codex.approval]` の `version`。起動した CLI の実測版を使います。 |
| `interpreter` | npm 版では `[codex.approval]` の `# interpreter = …` の行から先頭の `#` を削除し、表示された値を転記してください。ネイティブ版はコメントのままにし、以前の有効な指定があれば削除またはコメントアウトしてください。 |

### 3.2 App Server 用スキーマを生成する

Bridge の設定ファイルを保存したら、スキーマを生成してください。

```bash
./scripts/setup.sh generate-schema --config "$HOME/mcp-agent-bridge-install/config.toml"
```

「スキーマを保存しました」または「生成済みのスキーマを確認しました」と保存先が表示されたら、第4章へ進んでください。

### 3.3 CLI が見つからない場合やスキーマ生成を再開する場合

- CLI が見つからない場合は、`check-codex` に `--codex "/absolute/path/to/codex"` を付けてください。ネイティブの Mach-O 実行ファイルか、npm 版の JavaScript ランチャーを指定します。npm 版で Node.js が見つからなければ、`--node "/absolute/path/to/node"` で Mach-O 実行ファイルを指定してください。エイリアス、関数、ラッパーを使っている場合は実ファイルを特定してから進んでください。実行ファイルとリンク先は、導入先と Workspace の外に置いてください。
- スキーマ生成が中断した場合は、第3.2節のコマンドを再実行してください。既存スキーマの生成元を確認できない場合や別の CLI で生成していた場合は、旧スキーマを残し、`codex.schema_directory` に導入先の `private/` 内の未使用パスを指定してから生成してください。

## 4. Bridge の設定と専用認証を準備する

### 4.1 Bridge の設定を確認する

第2.2節の「設定ファイル:」に表示されたファイルに、第3章の CLI 設定が保存されていることを確認してください。標準の配置では、専用ホーム、スキーマ、DB、ログ、`sandbox` のパスは設定例のまま使えます。初回の MCP 接続確認までは、モデルへの送信、結果本文の返却、書き込みを無効のままにしてください。 [通常利用向け設定例](../config/config.example.toml)

### 4.2 Bridge 専用の Codex 設定を生成する

初回導入では、スキーマを生成し、第4.1節で Bridge の設定ファイルを確認したら、次を実行してください。

```bash
./scripts/setup.sh generate-config --config "$HOME/mcp-agent-bridge-install/config.toml"
```

「専用 Codex 設定を保存しました」または「専用 Codex 設定を確認しました」と表示されたら、第4.3節に進んでください。スクリプトは Bridge の設定ファイルを読み、専用 Codex ホームに別の `config.toml` を生成します。専用設定の更新にも `generate-config` を使ってください。

> **導入済みの Bridge の専用設定を確認・更新する場合**
>
> 同じ DB または専用 Codex ホームを使う Bridge をすべて停止してから操作してください。保存済みの内容を照合する場合は `--check`、Workspace の追加などで更新する場合は `--update` を付けてください。ロックを取得できないときは、Bridge の停止と他の導入支援操作の終了を確認してから再実行してください。 [設定変更](operations-manual.md#2-設定変更)

### 4.3 専用環境で ChatGPT にログインする

1. Bridge 専用の認証状態を確認してください。普段の Codex の認証ファイルや会話履歴をコピーしたり、認証ファイルの内容を表示・共有したりしないでください。

   ```bash
   ./scripts/setup.sh auth --config "$HOME/mcp-agent-bridge-install/config.toml" --status
   ```

2. 「専用の auth.json がありません」と表示された場合は、次を実行し、ブラウザで Bridge 用に選んだ ChatGPT アカウントにログインしてください。

   ```bash
   ./scripts/setup.sh auth --config "$HOME/mcp-agent-bridge-install/config.toml" --login
   ```

3. `--status` を再実行してください。「専用環境の ChatGPT 認証と auth.json の権限 (0600) を確認しました。」と表示されたら、第5章へ進んでください。手順1ですでにこの表示を確認した場合も第5章へ進めます。

> **導入済みの Bridge の認証を確認・更新する場合**
>
> 第4.2節と同様に、同じ DB または専用 Codex ホームを使う Bridge をすべて停止してから認証操作を行ってください。

> **ログインを中断した場合**
>
> ブラウザが開かない場合や操作を中断した場合は、ログイン操作を止め、`--status` で確認してください。既存の専用 `auth.json` がある間、スクリプトは新しいログインを開始しません。権限だけが原因であれば `--repair-permissions` で修正し、再び `--status` で確認してください。 [認証の障害・再認証](operations-manual.md#4-認証環境の管理)

### 4.4 利用開始後に調整する設定

設定を変更するときは、運用マニュアル第2章の手順に従ってください。 [運用マニュアル第2章「設定変更」](operations-manual.md#2-設定変更)

- 書き込みが必要な Workspace にだけ `allow_write = true` を設定してください。書き込ませる依頼では `workspace-write` を指定してください。読み取り専用の依頼には `read-only` を使い、`allow_agent_network` は `false` のままにしてください。 [作業範囲と権限制御](specification.md#3-作業範囲と権限制御)
- モデルへの送信を許可する手順は第6.1節を参照してください。結果本文が必要なら、DB への保存を `storage.retain_result`、クライアントへの返却を Workspace の `release.result_text` で個別に許可してください。成果物の本文を返す場合は、一覧と本文の許可に加えて、`artifact_content_paths` に必要な相対パスだけを指定してください。 [保存・返却と容量](operations-manual.md#5-保存領域とログの管理)
- 待機・実行期限とセッションの有効期限を変える場合は、設定例と各条件を確認してください。設定変更で既存セッションを再開できなくなる場合があります。 [設定例](../config/config.example.toml) · [期限](specification.md#42-期限と取消) · [セッション管理](specification.md#5-セッション管理)

## 5. MCP クライアントへ登録する

### 5.1 ChatGPT デスクトップアプリに登録する

ChatGPT デスクトップアプリを起動してください。**Settings** を開き、**MCP servers**、**Add server** の順に選んでください。追加画面で、第2.2節の表示を使って次の値を入力してください。 [デスクトップでの MCP サーバー登録](https://learn.chatgpt.com/docs/extend/mcp#configure-in-the-chatgpt-desktop-app)

| 項目 | 入力する値 |
| --- | --- |
| 登録名 | 既存の登録と区別できる名前（例 `mcp-agent-bridge`）。第5.3節で使うので控えてください。 |
| タイプ | `STDIO` |
| 起動用コマンド | 「実行ファイル:」に表示された絶対パス |
| 引数 | 第一引数は `--config`、第二引数は「設定ファイル:」に表示された絶対パス。独立した2つの引数として登録してください。 |
| 作業用ディレクトリ | 「配置しました:」に表示された導入先の絶対パス |

登録を保存し、アプリを再起動してください。通常利用は第5.3節、モックモードは第8章の手順4へ進んでください。Bridge はクライアントから起動してください。同じ DB を使う Bridge の多重起動はロック取得に失敗します。

> **作業用ディレクトリ**
>
> クライアントが Bridge を起動するときのディレクトリです。初期表示が `~/code` の場合も、導入先の絶対パスを入力してください。起動時に参照できる実在のディレクトリが必要です。`--config` に絶対パスを渡せば、起動時のディレクトリが変わっても同じ設定ファイルを読み込みます。設定内の相対パスは、その設定ファイルがあるディレクトリを基準に解決されます。通常利用で Codex が作業する場所は、ジョブで選んだ Workspace です。

> **登録を再開する場合**
>
> パスが分からなければ第2.2節の配置コマンドで確認してください。登録済みであれば、登録名、起動用コマンド、引数、作業用ディレクトリを確認し、使用するモードの接続確認へ進んでください。

> **MCP 登録の共有範囲**
>
> 同じ Codex ホストを使うデスクトップ、CLI、IDE の MCP 登録は共有されることがあります。登録を分ける必要がある場合は、独立した設定を使えるクライアントを選んでください。 [MCP 設定の共有範囲](https://learn.chatgpt.com/docs/extend/mcp#connect-codex-to-an-mcp-server)

### 5.2 他のローカル stdio 対応クライアントに登録する

クライアントの登録手順に従い、第5.1節の起動用コマンドと引数を登録してください。起動時の作業ディレクトリを指定できる場合は、導入先の絶対パスを使ってください。ChatGPT デスクトップアプリで引数を指定できない場合も、この方法を使ってください。登録後は、通常利用なら第5.3節、モックモードなら第8章の手順4へ進んでください。以降のプロンプトは、使用するクライアントの依頼方法に合わせて使ってください。

### 5.3 作業を投入する前に接続と設定を確認する

ChatGPT デスクトップアプリの入力欄の上で **Work** を選んでください。実行先に **Local** と **Cloud** が表示される場合は、この Mac 上の Bridge を使うために **Local** を選んでください。入力欄で `/mcp` を使い、今回の登録名が表示されることを確認してください。 [デスクトップアプリでのモード選択](https://learn.chatgpt.com/docs/app) · [Work の実行先](https://learn.chatgpt.com/docs/get-started-with-work#continue-work-across-devices)

`mcp-agent-bridge` を設定した MCP サーバーの登録名に合わせて、次のプロンプトを ChatGPT に送信してください。

```text
登録名「mcp-agent-bridge」の MCP サーバーだけを対象に、次の3つのツールを実行してください。

1. codex_get_server_info
2. codex_health
3. codex_list_workspaces

各ツールの実行結果を、ツール名とともに表示してください。ジョブは投入しないでください。
```

ChatGPT が表示した結果を次の表と照合してください。

| ツール | 標準構成で確認する値 |
| --- | --- |
| `codex_get_server_info` | `bridge_version` は導入した版（この手順では `0.1.0`）、`transport` は `stdio` |
| `codex_health` | `checks` の `configuration` と `storage` が `ok`、`storage_capacity` は `normal` または `warning` |
| `codex_list_workspaces` | `items` に `workspace_id=sandbox` があり、`allowed_profiles=["read-only"]`、`model_submission_allowed=false`、`release.result_text=false` |

通常利用の初回接続では `ready=false`、`cli`、`authentication`、`isolation` が `unavailable` でも、表の値がそろえば接続確認は完了です。CLI や認証の実行時検査はジョブの実行時に行われます。`warning` が出た場合は、ジョブを依頼する前に保存容量を確認してください。 [保存領域とログ](operations-manual.md#5-保存領域とログの管理)

登録名が見つからない場合、ツールが応答しない場合、表と値が違う場合は、登録名、起動用コマンド、引数、作業用ディレクトリを第5.1節の値と照合してください。接続できない場合は Bridge の標準エラーを確認してください。今回の初期設定を確認できたら、第6章へ進んでください。 [起動・導入時のエラー](operations-manual.md#71-最初に確認すること)

> **ツールを直接実行できるクライアントを使う場合**
>
> 今回の登録を選び、プロンプトにある3ツールを実行して、同じ表で結果を確認してください。

## 6. 最初の作業を確認する

### 6.1 確認用データと許可を用意する

1. 導入先の `workspaces/sandbox/` に `check.txt` を作り、`BRIDGE-CHECK-OK` と1行だけ記入してください。Workspace の場所を変えた場合は `workspaces.sandbox.path` を確認してください。同名ファイルがあれば、自分で作った確認用の通常ファイルで、同じ内容であると確認できたものだけを再利用してください。

   この動作確認には、ここで作成した `check.txt` を使ってください。依頼文や参照したファイルの情報は Codex サービスに送られることがあります。依頼文に機密情報や実際の業務データを含めず、`sandbox` にそうしたファイルがある場合は確認を進めないでください。 [読み取り専用と情報送信の許可](specification.md#32-情報の送信保存返却)

2. この動作確認では、モデルへの情報送信、結果本文の DB への保存、ChatGPT への結果本文の返却を有効にします。3つすべてを許可できることを確認してから、設定を変更してください。

   設定を編集する前に、この節の共通手順に従ってください。 [ジョブを確認してアプリを終了する](#ジョブを確認してアプリを終了する)

   第2.2節の「設定ファイル:」に表示された `config.toml` を開き、次の3項目を変更して保存してください。

   | 設定項目 | 値 |
   | --- | --- |
   | `workspaces.sandbox.allow_model_submission` | `true` |
   | `storage.retain_result` | `true` |
   | `workspaces.sandbox.release.result_text` | `true` |

   `allow_write` は `false` のままにしてください。この3項目の変更だけなら、専用 Codex 設定の再生成は不要です。

3. 設定を保存したら、ChatGPT デスクトップアプリを起動してください。第5.3節の方法で Work と実行先を選び、`/mcp` で今回の登録名を確認してください。登録名を置き換え、次のプロンプトを ChatGPT に送信してください。

   > 登録名「mcp-agent-bridge」の MCP サーバーで `codex_list_workspaces` を実行し、`sandbox` の `model_submission_allowed`、`release.result_text`、`allowed_profiles` を表示してください。ジョブは新規投入・再開しないでください。

   `model_submission_allowed` と `release.result_text` が `true`、`allowed_profiles` が `["read-only"]` であることを確認してください。設定を保存した後で中断した場合は、この手順から再開できます。

#### ジョブを確認してアプリを終了する

設定変更が終わるまで新しい作業の依頼を止めてください。次のプロンプトの登録名を置き換えて、ChatGPT に送信してください。

```text
登録名「mcp-agent-bridge」の MCP サーバーだけを対象に、codex_list で待機中・実行中・取消処理中のジョブを調べてください。
workspace_id は指定せず、この Bridge から確認できるすべての Workspace を対象にしてください。
status に queued、running、cancelling を1つずつ指定して照会してください。各状態について、next_cursor が null になるまで、同じ状態を指定し、返された next_cursor を次の cursor に使ってページを進めてください。
該当する各ジョブの Workspace ID、ジョブ ID、状態を表示してください。状態ごとに、全ページを確認して該当ジョブがなかった場合だけ「該当なし」と表示してください。
照会に失敗した場合や確認できなかったページがある場合は、その旨を表示してください。ジョブの新規投入・再開・取消は行わないでください。
```

該当するジョブがあれば、第7.1節の ID を指定する方法で、すべてが終端状態になるまで確認してください。その後、この一覧をもう一度確認してください。照会に失敗したり、状態やページを確認できなかったりした場合は、設定変更へ進まないでください。

3つの状態すべてで該当ジョブがいないことを確認したら、ChatGPT デスクトップアプリを前面に出し、`Command+Q` で終了してください。ウィンドウを閉じただけではアプリは終了しません。同じ DB または専用 Codex ホームを使う別の Bridge も停止していることを確認してから、設定変更へ進んでください。 [停止手順](operations-manual.md#12-停止)

> **他の MCP クライアントを使う場合**
>
> 同じ条件でジョブを照会し、該当するジョブがないことを確認したら、そのクライアントの機能で登録した Bridge を停止してください。サーバー単体を停止できない場合はクライアントを終了してください。設定の保存と必要な専用設定の更新が済んだら、同じ登録から接続し直してください。

### 6.2 読み取り専用のジョブを依頼する

第6.1節の確認が済んだら、登録名を置き換えて次のプロンプトを ChatGPT に送信してください。このジョブを実行すると、モデルの利用枠を消費します。

> 登録名 `mcp-agent-bridge` のサーバーの `sandbox` に、読み取り専用で「`check.txt` を読み、その1行だけを返してください」というジョブを1件投入してください。ジョブ ID を示し、終端後に結果を表示してください。

`codex_result` の `status` が `completed`、`release` が `released`、`final_response` が `BRIDGE-CHECK-OK` なら確認完了です。

> **すでに依頼した場合や受付応答が途切れた場合**
>
> 第7.1節の方法で、ジョブ ID から状態と結果を確認してください。ID が分からなければジョブ一覧で探してください。受付の有無が分かるまで再投入しないでください。
>
> **結果が得られない場合**
>
> 本文の保存と返却の両方が有効か確認してください。`MODEL_SUBMISSION_DISABLED` の場合は送信許可と再起動、`AUTH_UNAVAILABLE` の場合は専用認証とファイル権限を確認してください。 [結果とエラーの確認](operations-manual.md#31-ジョブの結果を判断する)

## 7. 実作業での利用方法

### 7.1 作業依頼と結果の確認

作業先と実行プロファイルを確認するには、登録名を置き換えて次のプロンプトを ChatGPT に送信してください。

> 登録名「mcp-agent-bridge」の MCP サーバーで `codex_list_workspaces` を実行し、Workspace ID と選べる実行プロファイルを表示してください。ジョブは新規投入・再開しないでください。

以下では第6章で使った `sandbox` を指定します。別の登録済み Workspace を使う場合は、プロンプトの `sandbox` をその ID に置き換えてください。

**作業を依頼し、受付結果を確認する**

登録名と作業内容を置き換え、次のプロンプトを ChatGPT に送信してください。実行プロファイルを変える場合は、対象の Workspace で使えるものを指定してください。

> 登録名「mcp-agent-bridge」の MCP サーバーで、Workspace「sandbox」に `read-only` で次の作業を依頼するジョブを `codex_submit` で1件投入してください。作業内容は〔作業内容〕です。受付の成否を表示してください。受け付けられた場合は、ジョブの終了を待たずに受付時の状態とジョブ ID（`job_id`）を表示してください。受付に失敗した場合は、ツールのエラーを表示してください。

ChatGPT の回答に表示されたジョブ ID を控えてください。Work の回答が画面から消えた場合は、元の Work セッションを保持し、第7.4節に進んでください。 [Work の回答が消えたとき](#74-work-の回答が消えたとき)

**ジョブ一覧からジョブ ID を確認する**

ジョブ ID が分からない場合や受付応答が途切れた場合は、登録名と Workspace ID を合わせて次のプロンプトを ChatGPT に送信してください。依頼した時刻が分かる場合は、その目安も添えてください。

> 登録名「mcp-agent-bridge」の MCP サーバーで `codex_list` を使い、Workspace「sandbox」の最近のジョブを調べてください。必要なら次のページも確認し、ジョブ ID（`job_id`）、受付時刻（`created_at`）、現在の状態（`status`）を表示してください。対象が特定できない場合は、候補を示して確認を求めてください。ジョブは新規投入・再開しないでください。

受付時刻や状態を照合し、対象を特定できてから次に進んでください。受付の有無が分かるまで再投入しないでください。クライアントに最初の `request_id` と実効入力が残っていれば、同じ組み合わせで照合できます。 [重複受付の条件](specification.md#43-重複受付の防止)

**ジョブ ID で状態と実行結果を確認する**

登録名と確認済みのジョブ ID を入れ、次のプロンプトを ChatGPT に送信してください。

> 登録名「mcp-agent-bridge」の MCP サーバーで、ジョブ ID〔ジョブ ID〕を `codex_status` で照会し、現在の状態を表示してください。終端済みなら、同じ ID で `codex_result` を実行し、結果を表示してください。指定のジョブが見つからない場合は、その旨を表示してください。ジョブは新規投入・再開しないでください。

`completed` を確認したら、依頼を達成できたかを結果本文、実際の差分、試験結果から判断してください。成果物の一覧や本文を許可している場合は `codex_artifacts` と `codex_artifact_content` で取得できます。一覧の収集範囲と、本文が保存時点の写しであることに注意してください。 [結果と成果物](specification.md#44-結果と成果物)

**セッション ID と再開元のジョブ ID**

- セッション ID は、セッションが作成された場合に限り、その会話を始めたジョブの ID です。控えがなければ、登録名を添え、「ジョブ ID〔ID〕から `codex_status` の `parent_job_id` をたどり、親が `null` の最初のジョブ ID を表示してください。ジョブは新規投入・再開しないでください」と ChatGPT に依頼してください。
- 再開には、同じセッションで `resume_eligibility.state=available` と表示されたジョブ ID を使ってください。控えていたジョブで確認できなければ、登録名と Workspace ID を添え、「同じ Workspace の完了済みジョブから、最初のジョブ ID が一致し、`codex_status` で `resume_eligibility.state=available` の候補を表示してください。ジョブは新規投入・再開しないでください」と ChatGPT に依頼してください。

### 7.2 ジョブの取消とセッションの再開・論理廃棄

第7.1節の方法で対象の ID を特定してください。再開や論理廃棄を使う場合は、第5.3節の `codex_get_server_info` の結果で、対応する項目（`resume_enabled` または `invalidate_session_enabled`）が `true` であることも確認してください。登録名と ID を置き換え、行いたい操作のプロンプトを ChatGPT に送信してください。

- **取消**

  > 登録名「mcp-agent-bridge」の MCP サーバーで、ジョブ ID〔ID〕を `codex_cancel` で取り消し、`codex_status` で終端状態を確認して表示してください。

  表示された `cancelled` などの終端状態を確認してください。取消までに行われたファイル変更は残ります。

- **再開**

  > 登録名「mcp-agent-bridge」の MCP サーバーで、ジョブ ID〔再開元のID〕を `parent_job_id` に指定し、`codex_resume` で同じ会話を再開してください。追加の作業は〔作業内容〕です。受付で返った新しいジョブ ID を表示してください。

  新しいジョブ ID を控え、第7.1節と同じ方法で状態と結果を確認してください。旧再開元の再開資格が受付後に `expired` と表示されても、新しく受け付けたジョブの進行状況は受付で返った ID で確認できます。

- **論理廃棄**

  > 登録名「mcp-agent-bridge」の MCP サーバーで、セッション ID〔ID〕の再開資格を `codex_invalidate_session` で取り消し、応答の状態を表示してください。

  応答の `invalidated` または `expired` を確認してください。ジョブ履歴と Codex の会話履歴は保持されます。 [再開と論理廃棄の条件](specification.md#5-セッション管理)

### 7.3 Workspaceの追加登録

新しい確認用ディレクトリを `my-app` として登録し、`sandbox` とは別の Workspace に読み取り専用でアクセスできることを確認します。

既存の Workspace や Bridge の管理領域と重ならない場所を選び、次のコマンドで空のディレクトリと確認用の `check.txt` を作成してください。例の場所がすでに使われている場合は、未使用のパスに置き換えてください。最後に表示された絶対パスを控えてください。

```bash
check_workspace="$HOME/bridge-my-app-check"
mkdir -m 700 "$check_workspace" &&
  printf '%s\n' 'MY-APP-CHECK-OK' > "$check_workspace/check.txt" &&
  (cd "$check_workspace" && pwd -P)
```

この確認には、作成した `check.txt` だけを使ってください。機密情報や業務データを置かないでください。Workspace の直下に `AGENTS.md`、`.codex`、`mcp.json` など Codex の設定や指示に影響する項目があると、実行は拒否されます。

1. 第6.1節の共通手順に従い、ジョブの終端を確認してからアプリを終了してください。 [ジョブを確認してアプリを終了する](#ジョブを確認してアプリを終了する)
2. `path` に確認用ディレクトリの絶対パスを指定し、次の例を第2.2節の「設定ファイル:」に表示された Bridge の設定ファイルに追加してください。Workspace ID と Project ID は英小文字で始まる1〜64文字とし、英小文字、数字、`-`、`_` を使えます。`my-app` が登録済みの場合は未使用の Workspace ID を選び、手順4〜5のプロンプトにも同じ ID を使ってください。

   この例では、モデルへの送信と、結果本文の DB への保存・クライアントへの返却を許可します。この3つを許可できることと、第6.1節で設定した `storage.retain_result = true` を確認してください。

   ```toml
   [workspaces.my-app]
   path = "/absolute/path/to/bridge-my-app-check"
   project_id = "app-development"
   allow_read = true
   allow_write = false
   allow_model_submission = true
   allow_agent_network = false

   [workspaces.my-app.release]
   result_text = true
   ```

3. 第1章で MCP Agent Bridge を clone したディレクトリへ移動し、専用設定を更新してください。`cd` には第1章で控えた絶対パス、`--config` には第2.2節の「設定ファイル:」に表示されたパスを指定してください。「専用 Codex 設定を保存しました」または「専用 Codex 設定を確認しました」と表示されたら次へ進んでください。

   ```bash
   cd "/absolute/path/to/mcp-agent-bridge" &&
     ./scripts/setup.sh generate-config --config "$HOME/mcp-agent-bridge-install/config.toml" --update
   ```

4. 専用設定の更新を確認したら、ChatGPT デスクトップアプリを起動してください。第6.1節の手順3と同様に今回の登録名を確認し、登録名と Workspace ID を置き換えて、次のプロンプトを ChatGPT に送信してください。

   > 登録名「mcp-agent-bridge」の MCP サーバーで `codex_list_workspaces` を実行し、`my-app` の `allowed_profiles`、`model_submission_allowed`、`release.result_text` を表示してください。ジョブは新規投入・再開しないでください。

   `allowed_profiles` が `["read-only"]`、`model_submission_allowed` と `release.result_text` が `true` であることを確認してください。

5. 登録名と Workspace ID を置き換え、次のプロンプトを ChatGPT に送信してください。

   > 登録名「mcp-agent-bridge」の MCP サーバーの Workspace「my-app」に、`read-only` で「直下の `check.txt` を読み、その1行だけを返してください」というジョブを1件投入してください。ジョブ ID を表示し、終端後に `codex_result` の `status`、`release`、`final_response` を表示してください。

   `status=completed`、`release=released`、`final_response` が `MY-APP-CHECK-OK` なら確認完了です。この値で、`sandbox` の確認とは別のファイルを読めたことを判断できます。

> **中断後に再開する場合**
>
> 設定を保存済みで、手順1で停止した Bridge がそのまま停止していれば、手順3から再開できます。停止を確認できない場合は手順1に戻ってください。一覧で追加を確認済みであれば手順5から再開できます。依頼済みの場合は、第7.1節の方法で同じジョブの状態と結果を確認してください。

個別ツールの入力や出力は、仕様書と MCP JSON Schema を参照してください。 [MCP インターフェース](specification.md#6-mcp-インターフェース) · [MCP JSON Schema](../schema/mcp-schema.json)

### 7.4 Work の回答が消えたとき

Work の回答が画面から消えても、Bridge がジョブを受け付け、待機中・実行中または完了済みのことがあります。重複投入や不要なモデル利用枠の消費を防ぐため、回答消失だけを理由に元のプロンプトをリトライしないでください。元の Work セッションを保持してください。

**元の Work セッションで回答を回収する**

次のプロンプトを、元の Work セッションへの新規メッセージとして送信してください。元のプロンプトのリトライや編集、Bridge のセッション再開（`codex_resume`）は行わないでください。

```text
直前の作業において、あなたの回答が画面上から消失しました。

作業の再実行は行わず、現在の会話コンテキストに保持されている情報だけを使用して、消失した回答の再提示を試みてください。

以下の情報が保持されているか確認してください。

- 直前の作業内容
- 実行済みの MCP ツール名と引数
- MCP ツールから取得した応答
- ジョブ ID および実行結果
- 作成済みの報告

元の回答をそのまま再提示できる場合は再提示してください。

元の回答が保持されていない場合は、保持されている実行証跡だけから報告を再構成してください。

原文の再提示、証跡からの再構成、回収不能な情報を明確に区別してください。

確認できない情報を推測で補完しないでください。報告には確認に必要な情報だけを含め、ツール引数や応答の全文、認証情報、秘密情報、公開ポリシーで制限された情報は出力しないでください。現在の公開ポリシーで返却を許可されているか確認できない結果本文は省いてください。

新たなツール呼び出し、MCP 操作、ジョブ投入、ファイルアクセス、作業の再実行は一切禁止します。

報告後は停止してください。
```

**回答を回収できた場合**

回収できたジョブ ID、実行状態、結果を確認してください。回収報告にある状態は元の照会時点の情報なので、必要に応じて次の読み取り専用手順で現在の状態や結果と照合してください。回収された報告と、別途取得した MCP 応答は、出典と確認時刻が分かるように記録してください。

**回答を回収できない場合や追加確認が必要な場合**

ここからの状態照会は、上の回収プロンプトとは別の操作です。元の MCP 登録と Workspace を対象に、既存ジョブの参照だけを行ってください。第7.1節の一覧と状態照会のプロンプトを使えます。この確認では、ジョブの投入・再開・取消は行わないでください。 [作業依頼と結果の確認](#71-作業依頼と結果の確認)

1. ジョブ ID が分からなければ、`codex_list` に `workspace_id` を指定して、依頼時刻と一覧の `created_at` などを照合してください。必要なら同じ絞り込み条件で `next_cursor` の値を `cursor` に指定して次のページを確認します。`CURSOR_INVALID` の場合は一覧の先頭から確認し直してください。
2. 対象を特定できたら、`codex_status` に `job_id` を指定し、`status` と `failure_code` を確認してください。`queued`、`running`、`cancelling` の間は、同じ ID を `codex_status` で照会し、終端を待ってください。
3. `completed` などの終端状態なら、必要に応じて `codex_result` に同じ `job_id` を指定してください。取得した本文（`final_response`）は `release=released` の場合に、公開ポリシーの範囲内で扱ってください。本文の取得には保存（`storage.retain_result`）と取得時点の返却許可（Workspace の `release.result_text`）が必要です。`withheld` は公開ポリシーや応答サイズなどの返却条件により本文を返せないこと、`unavailable` は返却が許可されていても保存本文がないことを示します。`INVALID_STATE` が返ったら `codex_status` で状態を確認し直してください。 [結果と成果物](specification.md#44-結果と成果物)

一覧に候補がない場合や `NOT_FOUND`、`WORKSPACE_UNKNOWN` が返る場合も、現在の登録や閲覧条件では対象が見えない可能性があります。MCP ツールが認識されない場合、候補が複数あり対象を絞れない場合、または対象や現在の状態を確定できない場合は、登録名、Workspace ID、依頼時刻、分かる範囲のジョブ ID と最後に確認した状態やエラーを添えて、管理者へ状態確認を依頼してください。対象や状態が不明な間は作業を進めず、再投入を見送ってください。 [管理者による状態確認](operations-manual.md#73-work-の回答消失時の状態確認)

**回収できる範囲**

回収依頼は Work の会話コンテキストに情報が残っている場合に役立つことがあります。Bridge 固有の回答復元機能はありません。回答の完全な復元、原文との文字単位の一致、回収依頼自体のモデル利用枠消費がゼロになることは保証されません。

## 8. モックモードで接続を試す

通常利用にモックモードの導入は不要です。次のような場合に、任意の試験として使ってください。

- 使用予定の MCP クライアントからローカル stdio で接続できるか、Codex CLI を準備する前に試したい場合。
- 通常利用で接続できないとき、モックでも同じ障害が起きるかを調べ、MCP 接続と通常利用に固有の構成を切り分けたい場合。
- Bridge 側のモデル利用なしで、ジョブの受付、状態照会、取消、結果の保存・返却などを試したい場合。Bridge の開発・改修時にも使えます。

モックモードだけを導入できます。Bridge は Codex CLI やモデル通信を使わず、固定の結果を返します。Codex CLI、Node.js、App Server 用スキーマ、Bridge 専用の ChatGPT 認証は準備不要です。ChatGPT Work に自然言語で依頼すると、クライアント自身のモデル利用は発生し得ます。

モックモードでは、実際のファイル操作やアクセス制御は確認できません。セッションの論理廃棄や有効期限など、確認対象外の機能は仕様書第8章を参照してください。 [仕様書第8章「試験用機能（モックモード）」](specification.md#8-試験用機能モックモード)

1. 第1章の手順1で MCP Agent Bridge を clone したディレクトリで、次を実行してください。「導入前確認に合格しました」と表示されたら次へ進んでください。

   ```bash
   ./scripts/setup.sh preflight --mock
   ```

2. 第2.1節に従い、Bridge と導入支援プログラムをビルドし、両方の実行ファイルを確認してください。
3. 第2.2節と同じ条件で、通常利用とは別の導入先を選んで配置してください。モック用の設定ファイルと DB は通常利用と分けてください。 [モック用設定例](../config/config.mock.example.toml)

   ```bash
   ./scripts/setup.sh setup-mock --dest "$HOME/mcp-agent-bridge-mock"
   ```

   第5.1節の手順で登録してください。他のクライアントを使う場合は第5.2節を参照してください。登録名は通常利用と区別できるものを選び、モック用の「実行ファイル:」に表示された絶対パスを起動用コマンド、「配置しました:」に表示された導入先の絶対パスを作業用ディレクトリに指定してください。引数は次の順で、独立した3つの引数として登録してください。

   1. `--mock`
   2. `--config`
   3. モック用の「設定ファイル:」に表示された絶対パス

   ChatGPT デスクトップアプリでは登録を保存し、アプリを再起動してください。登録が完了したら、この章の手順4へ進んでください。

4. ChatGPT デスクトップアプリでは、第5.3節の方法で Work と実行先を選び、`/mcp` でモック用の登録名を確認してください。同節の接続確認プロンプトにある登録名をモック用に置き換え、ChatGPT に送信してください。ツールを直接実行できるクライアントでは、モック用の登録を選び、同じ3ツールを実行してください。結果の版と `transport=stdio`、`ready=true` と `storage_capacity=normal` または `warning`、Workspace 一覧の `sandbox` と `audit` を確認してください。
5. 登録名をモック用に置き換え、次のプロンプトを ChatGPT に送信してください。

   > 登録名「mcp-agent-bridge-mock」の MCP サーバーの `sandbox` に、読み取り専用で「モック接続確認」というジョブを1件投入してください。ジョブ ID を示し、終端後に `codex_result` の結果を表示してください。

   `status=completed`、`backend=mock`、`final_response` が `Synthetic mock result.` なら確認完了です。`audit` では結果本文の返却を無効にしています。

> **中断した場合**
>
> 同じ配置コマンドを実行すると、導入先は「配置済みの導入先を確認しました:」に表示されます。登録済みなら起動用コマンド、引数、作業用ディレクトリを確認して手順4から進んでください。確認ジョブを依頼済みなら、第7.1節の方法でモック用サーバーのジョブを確認してください。
