ALTER TABLE llm_calls ADD COLUMN thinking_chars INTEGER NOT NULL DEFAULT 0;
ALTER TABLE llm_calls ADD COLUMN effort_fallback_retries INTEGER NOT NULL DEFAULT 0;
ALTER TABLE llm_calls ADD COLUMN thinking_degraded TEXT;
ALTER TABLE llm_calls ADD COLUMN max_tokens_fallback INTEGER NOT NULL DEFAULT 0 CHECK (max_tokens_fallback IN (0, 1));
