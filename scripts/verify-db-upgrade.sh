#!/usr/bin/env bash
# 専用のローカル / CI PG でのみ実行。既存 DB やシステムのロールを削除しない。
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DB="systivra_upgrade_$$"
TEMP="$(mktemp -d)"
cleanup() {
  psql -X -d postgres -q -c "DROP DATABASE IF EXISTS $DB;" >/dev/null 2>&1 || true
  rm -rf -- "$TEMP"
}
trap cleanup EXIT
psql -X -d postgres -v ON_ERROR_STOP=1 -q -c "CREATE DATABASE $DB;"
export PGDATABASE="$DB"
sql() { psql -X -v ON_ERROR_STOP=1 -tAc "$1"; }

for migration in "$ROOT"/migrations/*.sql; do
  name="$(basename "$migration")"
  [[ "${name%%_*}" > 033 ]] || ln -s "$migration" "$TEMP/$name"
done
MIGRATIONS_DIR="$TEMP" "$ROOT/deployment/postgres/init/10-apply-migrations.sh"
psql -X -v ON_ERROR_STOP=1 -q -f "$ROOT/deployment/postgres/roles.sql"
sql "INSERT INTO core.workspace (code, name) VALUES ('upgrade-sentinel', '変更しない');"
# 以前の初回 init と同じ「baseline しか記録されていない」状態。
sql "DELETE FROM core.schema_migration WHERE filename <> '000_baseline';"
if "$ROOT/scripts/migrate-catchup.sh" "$DB"; then
  echo "既存履歴を推測してはいけない" >&2; exit 1
fi
[ "$(sql "SELECT to_regclass('corpus.retrieval_run') IS NULL;")" = t ]
"$ROOT/scripts/migrate-catchup.sh" "$DB" --adopt-legacy-through=033
"$ROOT/scripts/migrate-catchup.sh" "$DB"
[ "$(sql "SELECT count(*) FROM core.workspace WHERE code = 'upgrade-sentinel' AND name = '変更しない';")" = 1 ]
[ "$(sql "SELECT count(*) FROM core.schema_migration WHERE filename <> '000_baseline';")" = "$(find "$ROOT/migrations" -maxdepth 1 -type f -name '*.sql' | wc -l | tr -d ' ')" ]
[ "$(sql "SELECT has_table_privilege('systivra_app', 'corpus.retrieval_run', 'INSERT') AND has_table_privilege('systivra_scheduler', 'corpus.chunk_relation', 'SELECT');")" = t ]

# PSQL がファイル末尾で失敗しても、そのファイルの DDL と適用記録は残らない。
for migration in "$ROOT"/migrations/*.sql; do
  name="$(basename "$migration")"
  [ -e "$TEMP/$name" ] || ln -s "$migration" "$TEMP/$name"
done
cat >"$TEMP/999_upgrade_probe.sql" <<'SQL'
CREATE TABLE core.upgrade_rollback_probe (id integer);
SELECT 1/0;
SQL
if MIGRATIONS_DIR="$TEMP" "$ROOT/scripts/migrate-catchup.sh" "$DB"; then
  echo "意図した検証用 DDL 失敗が見逃された" >&2; exit 1
fi
[ "$(sql "SELECT to_regclass('core.upgrade_rollback_probe') IS NULL AND NOT EXISTS (SELECT 1 FROM core.schema_migration WHERE filename = '999_upgrade_probe.sql');")" = t ]
echo "既存データ、履歴未記録時の停止、再実行、権限、DDL ロールバックを確認"
