#!/usr/bin/env bash
# K6 fix: a standalone, ops-runnable restore path mirroring
# commands/data.rs::db_restore_backup — picks the most recently modified
# backup (daily or pre-migration) and restores it, clearing stale WAL/SHM
# sidecars first. Intended for support use when the app can't start at all
# (so its own in-app "Restore from Backup" button is unreachable).
set -euo pipefail

APP_DATA_DIR="${DINERO_APP_DATA_DIR:-$HOME/Library/Application Support/com.dinero.app}"
DB_PATH="$APP_DATA_DIR/finance.db"
BACKUP_DIR="$APP_DATA_DIR/backups"

if [ ! -d "$BACKUP_DIR" ]; then
  echo "error: no backups directory found at $BACKUP_DIR" >&2
  exit 1
fi

MOST_RECENT=$(ls -t "$BACKUP_DIR"/finance.db.daily.bak "$BACKUP_DIR"/finance.db.bak.* 2>/dev/null | head -n1 || true)

if [ -z "$MOST_RECENT" ]; then
  echo "error: no backup files found in $BACKUP_DIR" >&2
  exit 1
fi

echo "This will overwrite $DB_PATH with $MOST_RECENT"
read -r -p "Continue? [y/N] " CONFIRM
if [[ "$CONFIRM" != "y" && "$CONFIRM" != "Y" ]]; then
  echo "Aborted."
  exit 1
fi

rm -f "$DB_PATH-wal" "$DB_PATH-shm"
cp "$MOST_RECENT" "$DB_PATH"
echo "Restored $DB_PATH from $MOST_RECENT"
echo "Start Dinero normally to continue."
