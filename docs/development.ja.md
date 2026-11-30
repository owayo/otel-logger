# 開発

<!-- standard:dev:start -->
[mise](https://mise.jdx.dev/) が必要です。ツールの版は `mise.toml` で固定しています。

```bash
make setup   # ツールチェーン (mise) と依存を取得する
make ci      # CI と同じ検査 (書き換えない)
```

| コマンド | 説明 |
|---|---|
| `make setup` | ツールチェーン (mise) と依存を取得する |
| `make build` | デバッグ版をビルドする |
| `make release` | リリース版をビルドする |
| `make run` | デバッグ版を実行する (引数は ARGS="...") |
| `make test` | テストを実行する |
| `make lint` | clippy を警告ゼロで通す |
| `make fmt` | コードを整形する (書き換える) |
| `make fmt-check` | 整形済みかを確かめる (書き換えない) |
| `make check` | 整形と静的検査 (書き換えない) |
| `make ci` | CI と同じ検査 (書き換えない) |
| `make install` | リリース版を INSTALL_PATH (既定 /usr/local/bin) に入れる |
| `make uninstall` | INSTALL_PATH から取り除く |
| `make clean` | ビルド成果物を消す |

`make` でターゲットの一覧を表示します。リリースは GitHub Actions で行います (**Actions → Release → Run workflow**)。
<!-- standard:dev:end -->

## 保存したテレメトリの再生

保存済み JSONL を集計器へ再生し、累計を出力します。サーバの稼働中も、再生時と同じようにファイルに記録した順序で集計します。

```bash
mise exec -- cargo run --release --locked --example replay_check -- otel-logger.jsonl
```

decode 失敗は stderr へ報告し、終了コードを非 0 にします。有効な batch の累計は診断用に出力しますが、検証成功には失敗 0 件が必要です。読み取りエラーでも非 0 で終了します。

## 実ログによる検証 (2026-12-01)

11 月 29 日・30 日のローカルログ 6,810 件と 9,911 件、成功した CI ジョブのログ 201 件を全件再生しました。デコード失敗は 0 件でした。トークン、コスト、リクエスト数、所要時間の独立集計と再生結果が一致し、各エージェントの累計はバケットの合計とも一致しました。

CI ログの Claude Code 2.1.332 では、API リクエストログ 35 件のトークンとコストが対応するメトリクスと一致しました。Codex 0.172.0 の SSE 完了ログは 51 件で、tool-only の 4 件を除くと、turn metrics と全トークン種別で一致しました。ローカルの Apps Server 0.171.0-alpha.13.2 でも、使用量のある SSE 完了ログ 5 件と turn metrics のトークン集計が一致しました。

## 実ログによる検証 (2026-11-12)

ローカルの11月11日・12日のログを固定し、完全な行である6,971 / 10,254 batchを全件、到着順に再生しました。decode 失敗は0件でした。独立した計算とtoken・cost・request count・durationの累計が一致し、各agentのtotalも全bucketの合計と一致しました。今回の検証には新しいCIアーティファクトを含めていません。

ログには Claude Code 2.1.322、Codex 0.167.0〜0.167.2、Desktop server の 0.167.0-alpha.3.2 / alpha.4.1 が含まれていました。Codex の SSE 完了312 / 759件のうち、既存の規則でtool-onlyの37 / 25件を除外しています。進行中のlogsとmetricsは到着範囲が違うため、単純な全量比較を回帰判定には使いません。

Claude のキャッシュ作成tokenは引き続き合計の `cache_creation_tokens` を使い、有効期間別やagent情報の追加属性からは重複加算しません。使用量を持たない `claude_code.compaction`、`claude_code.subagent_completed`、`codex.sandbox_outcome` は回帰テストの対象に加えました。集計の分岐を追加する必要はありませんでした。実ログや再生ファイルはリポジトリへ含めません。

## 依存の監査

RustSec advisory database で `Cargo.lock` を検査します。[cargo-audit](https://crates.io/crates/cargo-audit) は `mise.toml` で版を固定し、`make setup` でインストールします。

```bash
mise exec -- cargo audit
```

## Docker

コンテナイメージをビルドして動かす make のターゲットです。どれも `docker` を直接呼びます。

| コマンド | 説明 |
|---|---|
| `make docker` | 単体で動かす Docker イメージをビルドする |
| `make docker-run` | JSONL のディレクトリをマウントして単体のコンテナを起動する |
| `make up` / `make up-d` | イメージを作り直して compose のスタックを起動する (フォアグラウンド / バックグラウンド) |
| `make logs` | otel-logger のコンテナのログを追う |
| `make stats` | 起動中の otel-logger に `GET /stats` を送る |
| `make down` | compose のスタックを止めて削除する |

[設計判断の一覧](adr/README.md)
