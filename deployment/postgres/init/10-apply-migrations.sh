#!/usr/bin/env bash
# 初回起動時にマイグレーションを**ファイル名順に全部**当てる。
#
# 以前は docker-compose.yml に 1 ファイルずつ列挙していたため、
# 031〜033 の追加時に漏れ、`docker compose up` した DB だけ
# 列が足りない状態になっていた（列挙は必ず漏れる）。
# ここではディレクトリを丸ごと見るので、追加しても編集不要。
set -euo pipefail

# 既定はコンテナ内のパス。ローカル検証のときだけ差し替える。
MIGRATIONS_DIR="${MIGRATIONS_DIR:-/migrations}"
# 公式イメージの初期化対象を指定する。ローカル検証で指定済みの
# libpq 設定はそのまま優先する（既定 DB に誤って適用しない）。
if [ -z "${PGDATABASE:-}" ] && [ -n "${POSTGRES_DB:-}" ]; then
  export PGDATABASE="$POSTGRES_DB"
fi
if [ -z "${PGUSER:-}" ] && [ -n "${POSTGRES_USER:-}" ]; then
  export PGUSER="$POSTGRES_USER"
fi

if [ ! -d "$MIGRATIONS_DIR" ]; then
  echo "[init] $MIGRATIONS_DIR がマウントされていません" >&2
  exit 1
fi

count=0
applied=()
for migration in "$MIGRATIONS_DIR"/*.sql; do
  [ -e "$migration" ] || continue
  echo "[init] apply $(basename "$migration")"
  psql -X -v ON_ERROR_STOP=1 -1 -q -f "$migration"
  applied+=("$(basename "$migration")")
  count=$((count + 1))
done

if [ "$count" -eq 0 ]; then
  echo "[init] マイグレーションが 1 つも無い" >&2
  exit 1
fi

# 初回 init でも実際に適用したファイルを記録する。既存 DB の更新は
# scripts/migrate-catchup.sh を使用する（initdb は既存ボリュームで走らない）。
if [ "$(psql -X -v ON_ERROR_STOP=1 -tAc "SELECT to_regclass('core.schema_migration') IS NOT NULL;")" = "t" ]; then
  for name in "${applied[@]}"; do
    psql -X -v ON_ERROR_STOP=1 -q -v migration_name="$name" <<'SQL'
INSERT INTO core.schema_migration (filename) VALUES (:'migration_name') ON CONFLICT DO NOTHING;
SQL
  done
fi

echo "[init] applied $count migrations"
