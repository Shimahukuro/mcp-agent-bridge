# MCP Agent Bridge

![MCP Agent Bridgeの概要と利用イメージ](assets/mcp-agent-bridge-overview.png)

MCP Agent Bridge（以下「Bridge」）は、個人のソフトウェア開発者が、自分の Mac で MCP クライアントから Codex に作業を依頼するためのソフトウェアです。この README はバージョン `0.1.0` を対象とします。

MCP（Model Context Protocol）は、クライアントが外部ツールを呼び出すためのプロトコルです。MCP クライアントが Bridge を起動して依頼を送り、Bridge は同じ Mac 上で Codex CLI の App Server 機能を使って作業を依頼します。モデルとの通信やファイルを扱う作業は Codex CLI が担当します。作業先は、利用者が **Workspace** として登録したローカルディレクトリです。

## 主な特徴

- 依頼を**非同期ジョブ**として受け付け、作業の完了を待たずに ID を返します。その ID で状態の照会、取消、結果の取得ができます。待機と実行にはそれぞれ期限があります。
- 条件を満たすと、同じ Codex の会話（セッション）を**再開**して作業を続けられます。再開できる期間を設定でき、利用者の指示で再開資格を取り消すこともできます。この操作を「論理廃棄」と呼び、会話履歴は残ります。
- Codex の設定・認証・会話履歴は普段の Codex 環境と分けて、**専用の Codex 環境**に保存します。Bridge はジョブの履歴と再開情報をローカルの SQLite データベースに保存します。
- **モックモード**では、合成データを使って MCP クライアントとの接続やジョブ処理を確認できます。このとき Bridge は Codex CLI の起動やモデルとの通信を行いません。

## 動作環境

| 項目 | 通常利用の条件 |
| --- | --- |
| OS・CPU | 初回公開の正式対応環境は Apple Silicon 搭載の Mac（macOS arm64）です。DB ロックに必要な macOS の機能と検証範囲は [ソフトウェア要件](docs/specification.md#22-ソフトウェア要件) を参照してください。 |
| ビルド | macOS 付属の Bash、Rust/Cargo 1.89 以降、同梱 SQLite をコンパイルできる C ツールチェーンを利用者が用意します。 |
| Codex CLI | 利用者が用意します。Bridge の設定で指定した版の CLI と、その CLI で生成した App Server 用スキーマが必要です。npm 版の JavaScript ランチャーを使う場合は Node.js も必要です。 |
| 認証 | Bridge が利用する認証方式は、専用の Codex 環境に保存する ChatGPT 認証に限ります。 |
| MCP クライアント | ローカルの MCP サーバーを起動し、標準入出力（stdio）で接続できるクライアントを使います。 |

Apple Silicon 搭載の Mac で、npm 版 Codex CLI `0.172.0`、専用の ChatGPT 認証、MCP クライアントとして ChatGPT Work を用いた実モデルでの作業と会話の再開を確認しています。他の CLI バージョンでの同等動作は未検証です。 [動作確認の範囲](docs/specification.md#24-動作確認の範囲)

## 利用前に確認すること

- 同じ利用者が自分のコンピューターで導入・利用・管理する構成を想定しています。Bridge の接続方式はローカル stdio に限られ、複数利用者向けの認証や権限管理はありません。
- Workspace は設定や認証情報、データベースを置く管理領域と分けます。作業は既定で読み取り専用です。書き込みには、Workspace での書き込み許可と、ジョブでの書き込み可能な実行プロファイルの指定が必要です。Bridge は作業コマンドのネットワーク通信を許可しない構成を使います。これらの制限の適用は Codex CLI と OS に依存します。
- モデルへの情報送信は既定で無効です。Workspace で送信を許可すると、依頼文、参照したファイルの情報、再開する会話の履歴が Codex サービスに送られ得ます。結果本文・成果物・ログを MCP クライアントに返す許可は、モデルへの送信やローカルへの保存とは別に設定します。
- 取消・期限切れ・異常終了までに行われたファイル変更は残ることがあります。作業が終わったら、ジョブの状態と実際の変更を確認してください。

## 既知の制約

合成ジョブを使った試験で、ジョブの状態が切り替わるのを待つ間にタイムアウトが発生したことがあります。原因と実際の利用環境への影響は未確認です。応答が得られない場合は、同じ依頼を再送する前に[ジョブの状態を確認してください](docs/operations-manual.md)。

## 導入と利用

必要なソフトウェアを用意してソースを取得し、`./scripts/setup.sh preflight` を実行します。合格したら Bridge と導入支援プログラムをビルドして配置します。通常利用では次に Codex CLI、App Server 用スキーマ、Bridge の設定と専用認証を準備し、MCP クライアントに登録します。接続と設定を確認してから、最初の作業を読み取り専用で依頼します。 [導入手順](docs/user-manual.md#1-導入前の準備)

モックモードだけを利用する場合は `./scripts/setup.sh preflight --mock` を使います。ビルド環境とローカル stdio に対応する MCP クライアントがあれば接続を試せます。Codex CLI、Node.js、App Server 用スキーマ、Bridge 専用の ChatGPT 認証は不要です。 [モックモードの導入手順](docs/user-manual.md#8-モックモードで接続を試す)

Work の回答が画面から消えた場合は、元の Work セッションで回答の回収を試み、必要に応じて既存ジョブの状態を確認してください。 [Work の回答が消えたとき](docs/user-manual.md#74-work-の回答が消えたとき)

## ドキュメント

| 文書 | 内容 |
| --- | --- |
| [仕様書](docs/specification.md) | 提供機能、外部インターフェース、動作条件と制約 |
| [設計書](docs/design.md) | 内部構造と主要な処理方式 |
| [ユーザーマニュアル](docs/user-manual.md) | 導入、設定、利用方法 |
| [運用マニュアル](docs/operations-manual.md) | 継続運用、保守、バックアップと障害対応 |

## サポート・問い合わせ

Issue、Pull Request、GitHub Discussions、およびそれらへのコメントは、原則として日本語で記載してください。詳細と例外は[コントリビューションガイド](CONTRIBUTING.md#使用言語)を参照してください。

インストール、設定、操作方法についての質問は、[Q&Aを新規作成](https://github.com/Shimahukuro/mcp-agent-bridge/discussions/new?category=q-a)から投稿してください。リンクを開くと、GitHub DiscussionsのQ&Aカテゴリを選択した新規投稿フォームが表示されます。

質問には、以下の情報を記載すると状況を確認しやすくなります。

- 利用OSとCPUアーキテクチャ
- MCP Agent Bridgeのバージョン
- Codex CLIのバージョン
- 利用しているMCPクライアントとそのバージョン
- 実行した操作やコマンド
- 機密情報を除いたエラーメッセージ

不具合報告と機能要望は[GitHub Issues](https://github.com/Shimahukuro/mcp-agent-bridge/issues)を利用してください。

パスワード、APIキー、アクセストークン、認証情報、機密情報を含むプロンプト、セッション履歴、ジョブ実行結果などは、DiscussionやIssueへ投稿しないでください。

脆弱性の可能性がある問題は公開投稿せず、[Security Policy](.github/SECURITY.md)に従ってGitHubのPrivate vulnerability reportingから非公開で報告してください。

## ライセンス

Copyright (c) 2026 Shimahukuro

MCP Agent Bridge は [Apache License 2.0](LICENSE) で公開されます。第三者のライブラリやデータには、それぞれのライセンスが適用されます。 [第三者ライセンス](THIRD_PARTY_LICENSES.md)

本ソフトウェアは、開発者による設計・検証のもと、ChatGPT と Codex の開発支援を利用して作成しました。紹介用インフォグラフィックは ChatGPT の画像生成機能で作成し、公開者が許諾できる権利の範囲で Apache-2.0 の対象とします。第三者の商標その他の権利は、このライセンスによる許諾の対象外です。

MCP Agent Bridge は独立して開発された非公式ソフトウェアで、OpenAI による公認・推奨を受けたものではありません。
