-- What a restart has to know about an incident's alerts to go on with them.
--
-- folded: 1 while the down is folded into the alert of a monitor it depends
-- on: it was never announced itself, so its recovery is silent, and it is
-- announced should it outlive its cause. 0 otherwise.
--
-- recovery_owed: the channels that took the down and have not taken its
-- recovery yet, as a JSON array of their names. A channel is added when it
-- accepts the down and removed when it accepts the recovery, so a recovery
-- that a silence, a failing channel or a restart held back is still sent, and
-- a channel that never got the down does not get a recovery. NULL on every
-- incident written before this column: who took it was not recorded, so
-- nothing is owed for the closed ones (an upgrade sends no old recovery) and
-- the recovery of one still open goes to the monitor's channels, as before.
--
-- A constant default and a nullable column: ADD COLUMN is a schema-only
-- change, O(1) however large the database is.
ALTER TABLE incidents ADD COLUMN folded INTEGER NOT NULL DEFAULT 0;
ALTER TABLE incidents ADD COLUMN recovery_owed TEXT;

-- The outages in progress during the upgrade: one that names a cause was in
-- all likelihood folded into it. Taken for announced, each would send a
-- recovery nobody expects; taken for folded, it stays silent if it ends and
-- is announced if its cause is already back.
UPDATE incidents SET folded = 1
WHERE ended_at IS NULL AND cause IS NOT NULL AND notified = 1 AND local_only IS NULL;
