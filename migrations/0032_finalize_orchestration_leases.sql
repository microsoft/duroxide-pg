-- Copyright (c) Microsoft Corporation.
-- Licensed under the MIT License.

-- The advisory lock does not cover waits on individual rows or payload reads.
-- Start a new lease after those waits. A renewal, by contrast, must still
-- own a live lease when it finishes writing both deadlines.

DO $$
DECLARE
    v_schema_name TEXT := current_schema();
BEGIN
    EXECUTE format($fmt$
        CREATE OR REPLACE FUNCTION %1$I.fetch_orchestration_item(
            p_now_ms BIGINT,
            p_lock_timeout_ms BIGINT,
            p_min_version_packed BIGINT DEFAULT NULL,
            p_max_version_packed BIGINT DEFAULT NULL
        )
        RETURNS TABLE(
            out_instance_id TEXT,
            out_orchestration_name TEXT,
            out_orchestration_version TEXT,
            out_execution_id BIGINT,
            out_history JSONB,
            out_messages JSONB,
            out_lock_token TEXT,
            out_attempt_count INTEGER,
            out_kv_snapshot JSONB
        ) AS $fetch_orch$
        DECLARE
            v_instance_id TEXT;
            v_lock_token TEXT;
            v_locked_until BIGINT;
            v_statement_ms BIGINT := (EXTRACT(EPOCH FROM statement_timestamp()) * 1000)::BIGINT;
            v_lease_base_ms BIGINT := GREATEST(p_now_ms, v_statement_ms);
            v_elapsed_ms BIGINT;
            v_message_ids BIGINT[];
            v_published BIGINT;
            v_orchestration_name TEXT;
            v_orchestration_version TEXT;
            v_current_execution_id BIGINT;
            v_history JSONB;
            v_messages JSONB;
            v_kv_snapshot JSONB;
            v_lock_acquired INTEGER;
            v_max_attempt_count INTEGER;
        BEGIN
            LOOP
                v_instance_id := NULL;

                -- Phase 1: Find a candidate instance (no FOR UPDATE yet)
                -- When version filter is provided, join to instances+executions to filter
                IF p_min_version_packed IS NOT NULL THEN
                    SELECT q.instance_id INTO v_instance_id
                    FROM %1$I.orchestrator_queue q
                    LEFT JOIN %1$I.instances i ON i.instance_id = q.instance_id
                    LEFT JOIN %1$I.executions e ON e.instance_id = i.instance_id
                        AND e.execution_id = i.current_execution_id
                    WHERE q.visible_at <= TO_TIMESTAMP(p_now_ms / 1000.0)
                      AND NOT EXISTS (
                        SELECT 1 FROM %1$I.instance_locks il
                        WHERE il.instance_id = q.instance_id AND il.locked_until > p_now_ms
                      )
                      AND (
                        e.duroxide_version_major IS NULL
                        OR (e.duroxide_version_major * 1000000 + e.duroxide_version_minor * 1000 + e.duroxide_version_patch)
                           BETWEEN p_min_version_packed AND p_max_version_packed
                      )
                    ORDER BY q.visible_at, q.id
                    LIMIT 1;
                ELSE
                    SELECT q.instance_id INTO v_instance_id
                    FROM %1$I.orchestrator_queue q
                    WHERE q.visible_at <= TO_TIMESTAMP(p_now_ms / 1000.0)
                      AND NOT EXISTS (
                        SELECT 1 FROM %1$I.instance_locks il
                        WHERE il.instance_id = q.instance_id AND il.locked_until > p_now_ms
                      )
                    ORDER BY q.visible_at, q.id
                    LIMIT 1;
                END IF;

                IF NOT FOUND THEN
                    RETURN;
                END IF;

                -- Phase 2: Acquire instance-level advisory lock
                PERFORM pg_advisory_xact_lock(hashtext(v_instance_id));

                -- Phase 3: Re-verify the instance is still available with FOR UPDATE.
                -- If contention invalidated the candidate, keep searching.
                IF p_min_version_packed IS NOT NULL THEN
                    SELECT q.instance_id INTO v_instance_id
                    FROM %1$I.orchestrator_queue q
                    LEFT JOIN %1$I.instances i ON i.instance_id = q.instance_id
                    LEFT JOIN %1$I.executions e ON e.instance_id = i.instance_id
                        AND e.execution_id = i.current_execution_id
                    WHERE q.instance_id = v_instance_id
                      AND q.visible_at <= TO_TIMESTAMP(p_now_ms / 1000.0)
                      AND NOT EXISTS (
                        SELECT 1 FROM %1$I.instance_locks il
                        WHERE il.instance_id = q.instance_id AND il.locked_until > p_now_ms
                      )
                      AND (
                        e.duroxide_version_major IS NULL
                        OR (e.duroxide_version_major * 1000000 + e.duroxide_version_minor * 1000 + e.duroxide_version_patch)
                           BETWEEN p_min_version_packed AND p_max_version_packed
                      )
                    FOR UPDATE OF q SKIP LOCKED;
                ELSE
                    SELECT q.instance_id INTO v_instance_id
                    FROM %1$I.orchestrator_queue q
                    WHERE q.instance_id = v_instance_id
                      AND q.visible_at <= TO_TIMESTAMP(p_now_ms / 1000.0)
                      AND NOT EXISTS (
                        SELECT 1 FROM %1$I.instance_locks il
                        WHERE il.instance_id = q.instance_id AND il.locked_until > p_now_ms
                      )
                    FOR UPDATE OF q SKIP LOCKED;
                END IF;

                IF NOT FOUND THEN
                    CONTINUE;
                END IF;

                -- Only the instance row gets a provisional deadline. Its
                -- upsert can wait and does not fire a notification trigger.
                v_lock_token := 'lock_' || gen_random_uuid()::TEXT;
                v_locked_until := v_lease_base_ms + p_lock_timeout_ms;

                INSERT INTO %1$I.instance_locks (instance_id, lock_token, locked_until, locked_at)
                VALUES (v_instance_id, v_lock_token, v_locked_until, p_now_ms)
                ON CONFLICT(instance_id) DO UPDATE
                SET lock_token = EXCLUDED.lock_token,
                    locked_until = EXCLUDED.locked_until,
                    locked_at = EXCLUDED.locked_at
                WHERE %1$I.instance_locks.locked_until <= p_now_ms;

                GET DIAGNOSTICS v_lock_acquired = ROW_COUNT;

                IF v_lock_acquired = 0 THEN
                    CONTINUE;
                END IF;

                -- This takes the write locks without announcing an expiry.
                -- Remember the exact batch: later arrivals must stay queued.
                WITH claimed AS (
                    UPDATE %1$I.orchestrator_queue q
                    SET attempt_count = q.attempt_count + 1
                    WHERE q.instance_id = v_instance_id
                      AND q.visible_at <= TO_TIMESTAMP(p_now_ms / 1000.0)
                      AND (q.lock_token IS NULL OR q.locked_until <= p_now_ms)
                    RETURNING q.id, q.work_item, q.attempt_count
                )
                SELECT JSONB_AGG(work_item::JSONB ORDER BY id), MAX(attempt_count), ARRAY_AGG(id)
                INTO v_messages, v_max_attempt_count, v_message_ids
                FROM claimed;

                -- Step 5: Load instance metadata
                SELECT i.orchestration_name, i.orchestration_version, i.current_execution_id
                INTO v_orchestration_name, v_orchestration_version, v_current_execution_id
                FROM %1$I.instances i
                WHERE i.instance_id = v_instance_id;

                -- Step 6: Load history or implement fallback
                IF FOUND THEN
                    SELECT COALESCE(JSONB_AGG(h.event_data::JSONB ORDER BY h.event_id), '[]'::JSONB)
                    INTO v_history
                    FROM %1$I.history h
                    WHERE h.instance_id = v_instance_id AND h.execution_id = v_current_execution_id;

                    v_orchestration_version := COALESCE(v_orchestration_version, 'unknown');
                ELSE
                    SELECT COALESCE(JSONB_AGG(h.event_data::JSONB ORDER BY h.execution_id, h.event_id), '[]'::JSONB)
                    INTO v_history
                    FROM %1$I.history h
                    WHERE h.instance_id = v_instance_id;

                    IF JSONB_ARRAY_LENGTH(v_history) > 0 AND v_history->0 ? 'OrchestrationStarted' THEN
                        v_orchestration_name := v_history->0->'OrchestrationStarted'->>'name';
                        v_orchestration_version := v_history->0->'OrchestrationStarted'->>'version';
                        v_current_execution_id := 1;
                    ELSIF JSONB_ARRAY_LENGTH(v_messages) > 0 AND v_messages->0 ? 'StartOrchestration' THEN
                        v_orchestration_name := v_messages->0->'StartOrchestration'->>'orchestration';
                        v_orchestration_version := COALESCE(v_messages->0->'StartOrchestration'->>'version', 'unknown');
                        v_current_execution_id := COALESCE((v_messages->0->'StartOrchestration'->>'execution_id')::BIGINT, 1);
                    ELSIF JSONB_ARRAY_LENGTH(v_messages) > 0 AND v_messages->0 ? 'ContinueAsNew' THEN
                        v_orchestration_name := v_messages->0->'ContinueAsNew'->>'orchestration';
                        v_orchestration_version := COALESCE(v_messages->0->'ContinueAsNew'->>'version', 'unknown');
                        v_current_execution_id := 1;
                    ELSE
                        v_orchestration_name := 'Unknown';
                        v_orchestration_version := 'unknown';
                        v_current_execution_id := 1;
                    END IF;
                END IF;

                -- Load KV snapshot for this instance
                SELECT COALESCE(
                    jsonb_object_agg(
                        ks.key,
                        jsonb_build_object('value', ks.value, 'last_updated_at_ms', ks.last_updated_at_ms)
                    ),
                    '{}'::jsonb
                )
                INTO v_kv_snapshot
                FROM %1$I.kv_store ks
                WHERE ks.instance_id = v_instance_id;

                RETURN QUERY SELECT
                    v_instance_id,
                    v_orchestration_name,
                    v_orchestration_version,
                    v_current_execution_id,
                    v_history,
                    v_messages,
                    v_lock_token,
                    v_max_attempt_count,
                    v_kv_snapshot;

                -- RETURN QUERY buffers the result. Publish the token and the
                -- final deadline together so 0030 only announces that deadline.
                v_elapsed_ms := (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::BIGINT - v_statement_ms;
                IF v_elapsed_ms > 0 THEN
                    v_locked_until := v_locked_until + v_elapsed_ms;
                    UPDATE %1$I.instance_locks
                    SET locked_until = v_locked_until
                    WHERE instance_id = v_instance_id AND lock_token = v_lock_token;
                    IF NOT FOUND THEN
                        RAISE EXCEPTION 'Could not finalize the orchestration lease';
                    END IF;
                END IF;

                UPDATE %1$I.orchestrator_queue
                SET lock_token = v_lock_token, locked_until = v_locked_until
                WHERE id = ANY(v_message_ids);
                GET DIAGNOSTICS v_published = ROW_COUNT;
                IF v_published IS DISTINCT FROM cardinality(v_message_ids) THEN
                    RAISE EXCEPTION 'Could not publish the claimed orchestration messages';
                END IF;

                -- Publication includes the per-row notification triggers.
                -- Abort the entire claim, including the hints, if it ran late.
                v_elapsed_ms := (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::BIGINT - v_statement_ms;
                IF v_locked_until <= v_lease_base_ms + GREATEST(0, v_elapsed_ms) THEN
                    RAISE EXCEPTION 'Orchestration lease expired during claim publication'
                        USING ERRCODE = 'DX001';
                END IF;
                RETURN;
            END LOOP;
        END;
        $fetch_orch$ LANGUAGE plpgsql;
$fmt$, v_schema_name);

    EXECUTE format($fmt$
        CREATE OR REPLACE FUNCTION %1$I.renew_orchestration_item_lock(
            p_lock_token TEXT,
            p_now_ms BIGINT,
            p_extend_secs BIGINT
        )
        RETURNS VOID AS $renew_orch_lock$
        DECLARE
            v_instance_id TEXT;
            v_statement_ms BIGINT := (EXTRACT(EPOCH FROM statement_timestamp()) * 1000)::BIGINT;
            v_caller_ahead_ms BIGINT := GREATEST(p_now_ms, v_statement_ms) - v_statement_ms;
            v_original_until BIGINT;
            v_now_ms BIGINT;
            v_locked_until BIGINT;
        BEGIN
            SELECT il.instance_id INTO v_instance_id
            FROM %1$I.instance_locks il
            WHERE il.lock_token = p_lock_token
              AND il.locked_until > p_now_ms;

            IF NOT FOUND THEN
                RAISE EXCEPTION 'Lock token invalid, expired, or already released';
            END IF;

            PERFORM pg_advisory_xact_lock(hashtext(v_instance_id));

            -- Abandon locks the queue first. If it rolls back, the token
            -- survives but the original lease can expire during the wait.
            PERFORM 1 FROM %1$I.orchestrator_queue
            WHERE lock_token = p_lock_token
            FOR UPDATE;

            SELECT il.locked_until INTO v_original_until
            FROM %1$I.instance_locks il
            WHERE il.instance_id = v_instance_id
              AND il.lock_token = p_lock_token
            FOR UPDATE;

            v_now_ms := GREATEST(v_statement_ms, (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::BIGINT)
                + v_caller_ahead_ms;
            IF v_original_until IS NULL OR v_original_until <= v_now_ms THEN
                RAISE EXCEPTION 'Lock token invalid, expired, or already released';
            END IF;

            v_locked_until := GREATEST(v_original_until, v_now_ms + (p_extend_secs * 1000));

            UPDATE %1$I.orchestrator_queue
            SET locked_until = v_locked_until
            WHERE lock_token = p_lock_token;

            UPDATE %1$I.instance_locks
            SET locked_until = v_locked_until
            WHERE instance_id = v_instance_id
              AND lock_token = p_lock_token;

            -- SHARE allows SELECT FOR UPDATE but can still block the writes.
            IF NOT FOUND OR v_original_until <=
                (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::BIGINT + v_caller_ahead_ms THEN
                RAISE EXCEPTION 'Lock token invalid, expired, or already released';
            END IF;
        END;
        $renew_orch_lock$ LANGUAGE plpgsql;
$fmt$, v_schema_name);
END $$;
