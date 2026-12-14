# 第三者ライセンス

MCP Agent Bridge と導入支援プログラムには [Apache License 2.0](LICENSE) が適用されます。依存ライブラリと、それらに含まれる第三者のコードやデータには、それぞれのライセンスが適用されます。

依存ライブラリの名称と固定バージョンは、本体の [Cargo.lock](Cargo.lock) と導入支援プログラムの [Cargo.lock](scripts/support/Cargo.lock) を参照してください。初回リリースはソースコードのみを配布し、依存ライブラリのソースコードやバイナリは同梱しません。Codex CLI は別途導入する外部ソフトウェアで、配布物には含まれません。

## 依存ライブラリの利用条件

主なライセンスは MIT、Apache-2.0、およびその選択式です。一部のクレートには Unlicense、Zlib、LGPL-2.1-or-later、LLVM 例外付き Apache-2.0 などの選択肢があります。選択したライセンスに加えて適用されるデータ利用条件や、クレート内の個別の著作権・帰属表示も確認が必要です。

| 対象 | 確認結果 |
| --- | --- |
| `rmcp` | 同梱 `LICENSE` に MIT から Apache-2.0 への移行について記載があります。ライセンス変更の同意が得られていない旧寄稿には MIT が引き続き適用され、仕様を除く文書寄稿には CC-BY-4.0 が適用されます。`src/model/extension.rs` には `hyperium/http` の MIT コードを改変した旨の表示があります。MIT が残る箇所の全体は未確認です。 [rmcp 3.13.0 の LICENSE](https://github.com/modelcontextprotocol/rust-sdk/blob/rmcp-v3.13.0/LICENSE) · [http の MIT 原文](https://github.com/hyperium/http/blob/master/LICENSE-MIT) |
| 日時ライブラリ | `time` とその補助クレートは MIT または Apache-2.0 です。MCP SDK が依存する `jiff`、`jiff-core` と、ロックファイルに含まれる `jiff-static` は Unlicense または MIT です。 [time の配布情報](https://crates.io/crates/time/0.3.55) · [jiff の配布情報](https://crates.io/crates/jiff/1.1.1) |
| Unicode データ | `unicode-ident` と `unicode-normalization` では、コードの選択式ライセンスに加えて、由来データに Unicode-3.0 が適用されます。`regex-syntax` は Unicode データの旧版許諾文を `src/unicode_tables/LICENSE-UNICODE` に収録しています。`unicode-general-category` の生成テーブルは Unicode 16.0.0 由来です。該当データを配布する際は、各データに対応する著作権表示と許諾文を引き継ぎます。 [Unicode のデータ利用条件](https://www.unicode.org/copyright.html) · [Unicode 16.0.0 の元データ](https://www.unicode.org/Public/16.0.0/ucd/extracted/DerivedGeneralCategory.txt) |
| SQLite | Rust ラッパーの `rusqlite` と `libsqlite3-sys` は MIT です。`bundled` 機能でビルドする SQLite 3.55.0 には、SQLite のパブリックドメイン宣言が適用されます。 [SQLite の著作権説明](https://www.sqlite.org/copyright.html) |
| `sha2` | AArch64 向けの実装に Mbed TLS から改変した旨の表示があります。照合した Mbed TLS の実装は Apache-2.0 を選択できます。取り込み元の厳密なリビジョンは未確認です。 [Mbed TLS の SHA-256 実装](https://raw.githubusercontent.com/Mbed-TLS/mbedtls/mbedtls-3.6.5/library/sha256.c) · [SHA-512 実装](https://raw.githubusercontent.com/Mbed-TLS/mbedtls/mbedtls-3.6.6/library/sha512.c) |
| `libc` | Linux 向けの `ioctl` 補助関数には、GPL-2.0 表記の Linux カーネル内 Rust ファイルから改変した旨の記載があります。ABI の定数・式の実装にとどまるか、別途許諾が必要なコードを含むかは未確認です。Linux 向けバイナリや依存ソースを配布する前に、該当コードの収録範囲と利用条件を確認します。 [参照元の Linux ソース](https://raw.githubusercontent.com/torvalds/linux/8a696a29c6905594e4abf78eaafcb62165ac61f1/rust/kernel/ioctl.rs) |

`tracing-core` の `spin` 由来コード、`serde_json` の `lexical` 由来コード、`uuid` の Wasm 用 `getrandom` 由来コードにも個別の表示があります。該当部分を配布する場合は、それらの表示と適用される許諾文を確認します。

## 将来のバイナリ配布

ビルド済みバイナリのライセンス適合性は未確認です。配布前に、対象 OS、Cargo の機能設定、実際にリンク・同梱されるコードとデータを成果物ごとに確認します。対象には SQLite、Unicode データ、生成コード、Rust 標準ライブラリやランタイムも含まれます。該当するライセンス原文、著作権・帰属表示、上流の `NOTICE` を確認し、必要なものを配布物に収録します。
