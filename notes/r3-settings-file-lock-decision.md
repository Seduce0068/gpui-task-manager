---
type: Decision
title: "R3: 設定ファイルのクロスプロセスロック"
description: "fs4 選定理由・不採用候補・実装プロトコル・残リスク"
tags:
  - settings
  - locking
  - fs4
  - r3
status: draft
generated:
  at: "2026-11-28T19:50:00+09:00"
verified:
  by: "lead (parent agent)"
  at: "2026-11-28T23:11:57+09:00"
---

## 決定

ネイティブ版の設定保存に、兄弟ファイル `settings.json.lock` への
advisory exclusive lock を導入する。プロセス内 `SAVE_LOCK` を先に取り、
その後ファイルロックを取る（取得順は常にこの順）。

## 依存選定

`fs4 = "=1.1.0"` を `app/Cargo.toml` にピン留めした。選定理由は
rustix ベースの pure Rust で cross-platform（Unix は flock、
Windows は LockFileEx）、MSRV 1.75、既存の rustix 1.1.6 と同じ
スタック、非ブロッキング `try_lock` と `unlock` を提供すること。
監査記録は捏造せず `supply-chain/config.toml` に
`baseline-unreviewed` の exemption を追加したのみ。

依存監査ラウンドのポリシー（`Cargo.toml` 冒頭）は新規依存を導入しない方針を
維持する。R3 の機能実装で追加した `fs4` はこの方針への承認例外として記録する。
監査方針を維持しつつ、記述と実態の乖離を解消するためである。

## 不採用候補

- `fs2`: libc ベースで C 依存を再導入する。
- 自前 FFI: AGENTS §15 の `unsafe` 禁止に抵触。
- Web Locks / IndexedDB: ブラウザの API ではネイティブ
  プロセスを守れない。
- 設定ファイル自体への flock: 保存が temp + rename のため
  inode が変わり、ロックが追従しない。

## AGENTS §2 調査記録

`app/Cargo.toml:32` の「Rejected, recorded per AGENTS §2」主張に対応する
新規依存導入前の事前調査を観点別に記録する。調査日は 2026-11-28。

### 出典（一次情報）

- [fs4 README](https://github.com/al8n/fs4/blob/main/README.md)
- [fs2 FileExt トレイト](https://docs.rs/fs2/latest/fs2/trait.FileExt.html)

### 観点別の確認結果

- ライセンス: fs4 は `MIT OR Apache-2.0`（README に明記）。
- 脆弱性（advisory）: 確認の結果、未検出。
- 活発さ: fs4 1.1.0 を採用し、MSRV 1.75 を宣言。
- 保守性: rustix ベースの pure Rust で libc 依存を追加しない。
  既存の rustix 1.1.6 と同じスタック。
- 採用可否: fs4 を採用。fs2 は libc ベースで C 依存を再導入するため
  不採用（「不採用候補」と同一の理由）。

fs2 のライセンスと advisory は、不採用決定後に個別確認していないため未確認。

## プロトコル

1. `SAVE_LOCK` → ファイルロックの順で取得。
2. `try_lock` を 5〜25 ms のバックオフで最大 20 回。
   尽きたら `WouldBlock` を返し、固定の保存失敗通知に流す。
3. ロック中にディスクを 1 回だけ読み、競合判定とマージが
   同じスナップショットを見るようにした。
4. 破損退避の exists プローブ + rename と、ロード時の
   初回読みも同じロック内で行う。ロック取得失敗時は
   従来のフォールバックを使い起動を止めない。

## 残リスク

- ロックを守らない writer は従来どおり LWW のまま。
- Windows の rename とロックハンドルの相互作用は
  CI check のみ（実機検証なし）。
- `SAVE_CONFLICT` の意味と通知文言は変更しない。
- 純粋マージ `merged_map_with_baseline` は変更しない。

## 検証状況

### 文書担当側の実施範囲

本記録の更新段階では formatter / build / test を未実施。
`Cargo.lock` の再生成とゲート実行は検証担当が実施した。

### 検証担当の Runtime Proof（2026-11-28）

- `cargo vet --locked`: 816 exempted。
- `Cargo.lock` 再生成: `fs4` 1.1.0 のみ追加。
- `cargo clippy -D warnings`: 成功。
- unit 59 / cross-process 65: 成功。
- markdownlint: 0 issues。

検証日時は frontmatter の `verified.at` に記録した。

### 未確認のゲート

- Windows / macOS の実機実行（CI check のみで実機検証なし）。
