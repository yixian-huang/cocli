-- When a Runtime took the delivery into a turn. A failure after this point is
-- never retried automatically: the turn may already have had side effects.
ALTER TABLE delivery_queue ADD COLUMN accepted_at TEXT;
