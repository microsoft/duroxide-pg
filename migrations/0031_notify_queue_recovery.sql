-- Copyright (c) Microsoft Corporation.
-- Licensed under the MIT License.

-- Keep the activation state of all six triggers. Only the transaction
-- replaying a failed NOTIFY commit needs to omit its wakeups.
CREATE OR REPLACE FUNCTION duroxide_notify_queue_work()
RETURNS TRIGGER
LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp
AS $notify$
BEGIN
    IF pg_catalog.current_setting('duroxide_pg.suppress_notifications', true) = 'on' THEN
        RETURN NULL; -- All callers are AFTER triggers.
    END IF;

    IF TG_TABLE_NAME = 'sessions' THEN
        PERFORM pg_catalog.pg_notify(
            'duroxide_pg_' || pg_catalog.format('%I.worker_queue', TG_TABLE_SCHEMA)::pg_catalog.regclass::pg_catalog.oid::TEXT,
            NEW.locked_until::TEXT
        );
        RETURN NEW;
    ELSIF TG_OP = 'DELETE' THEN
        -- Acknowledgment consumes claimed rows and releases the instance lock
        -- in one transaction; NOTIFY is delivered only after that commit.
        PERFORM pg_catalog.pg_notify('duroxide_pg_' || TG_RELID::TEXT, '0');
        RETURN OLD;
    ELSIF TG_OP = 'UPDATE' AND TG_TABLE_NAME = 'orchestrator_queue' THEN
        IF OLD.lock_token IS NOT NULL AND NEW.lock_token IS NULL THEN
            -- Other visible messages can run even when this message is delayed.
            PERFORM pg_catalog.pg_notify('duroxide_pg_' || TG_RELID::TEXT, '0');
        END IF;
    END IF;

    PERFORM pg_catalog.pg_notify(
        'duroxide_pg_' || TG_RELID::TEXT,
        CASE WHEN NEW.lock_token IS NOT NULL THEN NEW.locked_until::TEXT
             ELSE pg_catalog.ceil(EXTRACT(EPOCH FROM NEW.visible_at) * 1000)::BIGINT::TEXT
        END
    );
    RETURN NEW;
END;
$notify$;
