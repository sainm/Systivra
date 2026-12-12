# Fumishiru（文標）への名称変更

製品名、Web・レポート・OpenAPI の表示、MCP のクライアント／サーバー名、
開発用コマンドと新規の定期実行テンプレートを Fumishiru に統一しました。
GitHub リポジトリの URL は `sainm/Systivra` のままです。

## 既存環境のアップグレード

- **PostgreSQL・Compose**：DB 名、`systivra_app`／`systivra_worker`／`systivra_scheduler`、SQL マイグレーション、Compose のサービスとボリュームキーは変更しません。同じチェックアウトまたは従来と同じ Compose プロジェクト名（`-p`／`COMPOSE_PROJECT_NAME`）で更新してください。ディレクトリを変える場合、先に既存プロジェクト名とボリュームを確認します。改名のために DB／ボリュームを作り直したり、`docker compose down -v` を実行したりする必要はありません。
- **実行ファイル**：ソースからの実行は `cargo run --bin fumishiru-api` と `cargo run --bin fumishiru-worker`。既存の Docker entrypoint を上書きしている環境向けに、イメージ内の旧名は互換リンクとして維持します。ホスト上の独自の実行スクリプト／ログフィルターは新しい名前に更新してください（例：`RUST_LOG=info,fumishiru_api=debug`）。
- **環境変数**：`FUMISHIRU_DATA_DIR`／`FUMISHIRU_PDF_FONT` を優先し、未設定または空なら旧 `SYSTIVRA_DATA_DIR`／`SYSTIVRA_PDF_FONT` を使用します。Runner の URL・ログイン設定も同じ接頭辞を使い、新設定がなければ旧設定にフォールバックします。既存の保存先は移動しません。検証スクリプトの接頭辞は `FUMISHIRU_` に更新してください。
- **連携・利用者設定**：セッション／OIDC Cookie、SCIM ロール拡張 URN、Problem Details の `type`、SIEM の `X-Systivra-Signature` は外部契約のため維持します。既存 OIDC クライアント ID は変更不要です。ブラウザーの言語は旧キーから引き継ぎ、新キーに保存します。過去の監査データは書き換えません。
- **定期実行**：既存の systemd／launchd 設定は、旧配置と設定ファイルを維持する限り、従来のバックアップ／転送スクリプトを使えます。新規配置の雛形は `deployment/systemd/fumishiru-*` と `deployment/launchd/com.fumishiru.*`。切り替える場合はユーザー、作業ディレクトリ、環境ファイル、出力先を確認し、新旧を同時に稼働させないでください。

### 開発・受入用の認証情報

開発データの登録とブラウザー受入には `SEED_PASSWORD`、既存ユーザーで
実行する Python 評価と Runner には `FUMISHIRU_PASSWORD` を同じ開発用の値で
設定します。SSO 検証は `SSO_EVAL_PASSWORD` を使用します。専用 DB を構築する
評価と SIEM モックの一時秘密は実行時に生成します。リポジトリに平文の固定
テスト口令は格納しません。既存環境のパスワード自体は変更しません。
