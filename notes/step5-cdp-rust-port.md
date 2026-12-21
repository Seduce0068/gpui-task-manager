---
type: Implementation Report
title: CDP Runtime Proof スクリプトの Rust 移植（Step 5）
description: Python 製 CDP 検証スクリプト 4 本を共通基盤 + 4 バイナリへ移植し、--self-check の Python 互換性を CI で検証した記録
tags: [cdp, runtime-proof, rust, wasm, verification]
generated: 2026-12-21T22:27:27+09:00
status: verified
---

## 結論

- ルート workspace に `tools/cdp-verify`（クレート `tm-cdp-verify`）を追加し、
  既存の 4 本の Python CDP スクリプトを Rust バイナリへ移植した。
  - `poc-wasm/scripts/cdp_verify.py` → `cdp_verify`
  - `web/scripts/cdp_verify_web.py` → `cdp_verify_web`
  - `web/scripts/cdp_verify_settings.py` → `cdp_verify_settings`
  - `web/scripts/cdp_verify_ime.py` → `cdp_verify_ime`
- 共通基盤（CDP WebSocket クライアント、DOM 座標・レイアウト計算、状態フック解析、
  ネットワーク/コンソール分類、引数解析、静的サーバ、Chrome 起動）をライブラリへ集約した。
- 依存追加は既存 workspace の `serde_json` のみで、外部 WebSocket クライアントや
  `rust-script` は追加していない。WebSocket（RFC 6455）・HTTP GET・Base64・簡易静的
  HTTP サーバは `std` で実装した。
- 4 本すべての `--self-check` は Python 版と終了コード・JSON 出力（`script` / `mode` /
  `passed` / `failures`）が一致する。CI の `cdp-verify` ジョブで Python 版と Rust 版を
  実行し、JSON の完全一致と合格を検証する。
- 既存の `.py` ファイルは呼び出し元・CI 互換性確認が完了するまで削除せず残している。

## 構成

| パス | 内容 |
|---|---|
| `tools/cdp-verify/src/ws.rs` | `std` 実装の WebSocket クライアント（マスク、ping/pong、断片化、128 MiB 上限） |
| `tools/cdp-verify/src/cdp.rs` | CDP 接続、`call` / `evaluate` / `drain`、クリック・キー・ホイール・スクリーンショット |
| `tools/cdp-verify/src/dom.rs` | DOM rect 式、座標計算、viewport、状態フック式、JS 式定数 |
| `tools/cdp-verify/src/layout.rs` | `src/shell.rs` と同期するレイアウト定数・列中心・テーマボタン・IME clip |
| `tools/cdp-verify/src/proof.rs` | `data-gpui-proof` 解析（Web/IME の差分を維持）、ネットワーク要求分類 |
| `tools/cdp-verify/src/console.rs` | コンソール / Log / 例外の分類と Python 互換文字列化 |
| `tools/cdp-verify/src/process.rs` | `std` の静的ファイル配信サーバと Chrome 起動・停止 |
| `tools/cdp-verify/src/bin/*.rs` | 4 スクリプト本体（CLI 引数・`--self-check`・実機 CDP 検証） |

## 方針と不採用候補

- **workspace binary を採用**: `cargo fmt` / `clippy` / `test` / `doc` / `cargo vet` /
  `cargo machete` の既存ゲートと `forbid(unsafe_code)` の対象に直接乗るため。
- **`rust-script` を不採用**: CI の依存監査・clippy・ファイルサイズ上限の対象外になり、
  実行時キャッシュ依存も増えるため。
- **外部 WebSocket / HTTP クレートを不採用**: 新規 crate 追加は supply-chain の
  `baseline-unreviewed` と cargo-deny の確認対象を広げるため。CDP クライアントに必要な
  機能は `std` + 既存 `serde_json` で賄える。
- **`serde_json` の既存依存を利用**: `Cargo.toml` の workspace 依存に既に存在し、
  supply-chain の exempt 済みバージョンから変更がない。

## 検証

- `python3 <各スクリプト> --self-check` と
  `cargo run -p tm-cdp-verify --bin <対応バイナリ> -- --self-check` の出力を 4 本すべてで比較し、
  JSON が完全一致して `passed: true` / `failures: []` になることを確認した。
- Rust 側のユニットテスト（Base64 往復）と workspace の fmt / clippy / test を実行する。
- 実機 CDP 検証（ヘッドレス Chrome + アプリ描画）は従来どおり開発ホストで手動実行する。
  CI ランナーでは canvas 描画が不安定なため、オフライン `--self-check` と移植パリティを
  ゲートとしている。

## 互換性と既知の制約

- `.py` と Rust 版は同じ状態フック・同じ DOM セレクタ・同じレイアウト定数を使う。
  レイアウトを変えた場合は `src/shell.rs`、`web/scripts/cdp_verify_*.py`、
  `tools/cdp-verify/src/layout.rs` を同時に更新する必要がある。
- Rust 版の実機 CDP 検証は Linux 開発ホスト（Chrome / Chromium / Edge のいずれか）を前提とする。
  `--self-check` は OS 非依存で、Windows / macOS の `cargo check --workspace` でも型検査される。
- 証拠 JSON のキー順は `serde_json` の map 順（ソート済み）になる。内容（キーと値）は
  Python 版と同一で、JSON としての互換性は保たれる。
