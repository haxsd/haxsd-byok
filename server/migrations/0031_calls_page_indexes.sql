-- 调用记录页按 status 过滤、按时间倒序分页；游标式翻页与统计都走这两条索引，
-- 否则每次刷新都要扫全表。
CREATE INDEX IF NOT EXISTS llm_calls_status_created
ON llm_calls(status, created_at_ms DESC);

CREATE INDEX IF NOT EXISTS cursor_run_traces_route_status_received
ON cursor_run_traces(route, status, received_at_ms DESC);
