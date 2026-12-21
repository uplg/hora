-- The highest incident id ever given, so that none is given twice: `incidents`
-- has no AUTOINCREMENT, and once its newest row is purged SQLite hands the
-- same id out again. Kept in `meta` rather than by rebuilding the table;
-- `insert_incident_start` moves it on.
INSERT OR IGNORE INTO meta (key, value)
SELECT 'incident_last_id', MAX(id) FROM incidents HAVING MAX(id) IS NOT NULL;

-- /history and the timeline read the newest pushed alerts of every monitor
-- (`ORDER BY created_at DESC, id DESC LIMIT n`), and the retention sweep the
-- oldest: with only the monitor-led index, each scanned and sorted the whole
-- table. It holds a year of alerts at most, so this builds quickly.
CREATE INDEX IF NOT EXISTS idx_pushed_alerts_created
    ON pushed_alerts (created_at DESC, id DESC);
