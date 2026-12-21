//! 仅存进程内存的推理回放缓存（LRU + TTL 过期 + 字节/条数双上限，零落盘、永不进 wire）。
//!
//! 用于在 DeepSeek (`reasoning_content`)、OpenAI Responses (`encrypted_content`)、
//! Anthropic (`thinking.signature`) 及插件模型连续执行工具轮次时，在本地无痕回放
//! `ProviderReplayState`，而不向 Antigravity wire 的 `thoughtSignature` 塞入任何私有载荷。

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::model::ProviderReplayState;

const DEFAULT_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_ENTRIES: usize = 4096;
const MAX_BYTES: usize = 32 * 1024 * 1024;

fn approx_entry_bytes(entry: &ProviderReplayState) -> usize {
    serde_json::to_string(&entry.value).map_or(128, |text| text.len() + 64)
}

struct CacheSlot {
    entry: ProviderReplayState,
    inserted_at: Instant,
    last_accessed: Instant,
    approx_bytes: usize,
}

struct CacheStore {
    slots: HashMap<String, CacheSlot>,
    total_bytes: usize,
}

pub struct ReplayCache {
    store: Mutex<CacheStore>,
    ttl: Duration,
    max_entries: usize,
    max_bytes: usize,
}

impl Default for ReplayCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ReplayCache {
    pub fn new() -> Self {
        Self {
            store: Mutex::new(CacheStore {
                slots: HashMap::new(),
                total_bytes: 0,
            }),
            ttl: DEFAULT_TTL,
            max_entries: MAX_ENTRIES,
            max_bytes: MAX_BYTES,
        }
    }

    /// 写入主回合键，并在有工具调用时同时索引 `call_ids` 与规范化工具内容签名
    pub fn insert(
        &self,
        text: &str,
        tool_calls: &[(String, String, String)],
        entry: ProviderReplayState,
    ) {
        let now = Instant::now();
        let entry_bytes = approx_entry_bytes(&entry);
        let turn_key = assistant_turn_key(text, tool_calls);
        let call_ids: Vec<String> = tool_calls
            .iter()
            .filter(|(id, _, _)| !id.trim().is_empty())
            .map(|(id, _, _)| id.clone())
            .collect();

        let mut keys = Vec::new();
        if !turn_key.is_empty() {
            keys.push(turn_key);
        }
        if !call_ids.is_empty() {
            keys.push(call_ids_key(&call_ids));
        }
        if !tool_calls.is_empty() {
            keys.push(tools_signature_key(tool_calls));
        }
        if keys.is_empty() {
            return;
        }

        let mut guard = self.store.lock().unwrap_or_else(|error| error.into_inner());
        self.evict_expired(&mut guard, now);

        for key in keys {
            if let Some(prev) = guard.slots.remove(&key) {
                guard.total_bytes = guard.total_bytes.saturating_sub(prev.approx_bytes);
            }
            while !guard.slots.is_empty()
                && (guard.slots.len() >= self.max_entries
                    || guard.total_bytes.saturating_add(entry_bytes) > self.max_bytes)
            {
                let Some(lru_key) = guard
                    .slots
                    .iter()
                    .min_by_key(|(_, slot)| slot.last_accessed)
                    .map(|(key, _)| key.clone())
                else {
                    break;
                };
                if let Some(removed) = guard.slots.remove(&lru_key) {
                    guard.total_bytes = guard.total_bytes.saturating_sub(removed.approx_bytes);
                }
            }
            guard.total_bytes = guard.total_bytes.saturating_add(entry_bytes);
            guard.slots.insert(
                key,
                CacheSlot {
                    entry: entry.clone(),
                    inserted_at: now,
                    last_accessed: now,
                    approx_bytes: entry_bytes,
                },
            );
        }
    }

    pub fn lookup(
        &self,
        text: &str,
        tool_calls: &[(String, String, String)],
    ) -> Option<ProviderReplayState> {
        let now = Instant::now();
        let mut guard = self.store.lock().unwrap_or_else(|error| error.into_inner());
        self.evict_expired(&mut guard, now);

        let turn_key = assistant_turn_key(text, tool_calls);
        if !turn_key.is_empty() {
            if let Some(slot) = guard.slots.get_mut(&turn_key) {
                slot.last_accessed = now;
                return Some(slot.entry.clone());
            }
        }

        let call_ids: Vec<String> = tool_calls
            .iter()
            .filter(|(id, _, _)| !id.trim().is_empty())
            .map(|(id, _, _)| id.clone())
            .collect();
        if !call_ids.is_empty() {
            let cid_key = call_ids_key(&call_ids);
            if let Some(slot) = guard.slots.get_mut(&cid_key) {
                slot.last_accessed = now;
                return Some(slot.entry.clone());
            }
        }

        if !tool_calls.is_empty() {
            let sig_key = tools_signature_key(tool_calls);
            if let Some(slot) = guard.slots.get_mut(&sig_key) {
                slot.last_accessed = now;
                return Some(slot.entry.clone());
            }
        }
        None
    }

    fn evict_expired(&self, store: &mut CacheStore, now: Instant) {
        let ttl = self.ttl;
        let mut removed_bytes = 0usize;
        store.slots.retain(|_, slot| {
            let keep = now.duration_since(slot.inserted_at) < ttl;
            if !keep {
                removed_bytes = removed_bytes.saturating_add(slot.approx_bytes);
            }
            keep
        });
        store.total_bytes = store.total_bytes.saturating_sub(removed_bytes);
    }
}

/// 将 JSON 文本规范化为键名排序的紧凑 JSON（非 JSON 回退为 trim 后原文）
pub fn canonicalize_json_str(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(val) => {
            let sorted = sort_json_keys(val);
            serde_json::to_string(&sorted).unwrap_or_else(|_| trimmed.to_string())
        }
        Err(_) => trimmed.to_string(),
    }
}

fn sort_json_keys(val: Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut btree = BTreeMap::new();
            for (key, value) in map {
                btree.insert(key, sort_json_keys(value));
            }
            let mut sorted_map = Map::with_capacity(btree.len());
            for (key, value) in btree {
                sorted_map.insert(key, value);
            }
            Value::Object(sorted_map)
        }
        Value::Array(arr) => Value::Array(arr.into_iter().map(sort_json_keys).collect()),
        other => other,
    }
}

/// 生成某一轮助手输出的稳定规范哈希（规范化参数键序，不依赖空格或随机时间戳）
pub fn assistant_turn_key(text: &str, tool_calls: &[(String, String, String)]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"turn:");
    hasher.update(text.trim().as_bytes());
    for (id, name, args_json) in tool_calls {
        hasher.update([0]);
        hasher.update(id.trim().as_bytes());
        hasher.update([1]);
        hasher.update(name.trim().as_bytes());
        hasher.update([2]);
        hasher.update(canonicalize_json_str(args_json).as_bytes());
    }
    hex::encode(&hasher.finalize()[..16])
}

fn call_ids_key(call_ids: &[String]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"calls:");
    for id in call_ids {
        hasher.update(id.trim().as_bytes());
        hasher.update([0]);
    }
    format!("c:{}", hex::encode(&hasher.finalize()[..16]))
}

fn tools_signature_key(tool_calls: &[(String, String, String)]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"toolsig:");
    for (_, name, args_json) in tool_calls {
        hasher.update([1]);
        hasher.update(name.trim().as_bytes());
        hasher.update([2]);
        hasher.update(canonicalize_json_str(args_json).as_bytes());
    }
    format!("t:{}", hex::encode(&hasher.finalize()[..16]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_state(text: &str) -> ProviderReplayState {
        ProviderReplayState {
            provider_kind: "openai_chat".into(),
            value: json!({"reasoning_content": text}),
        }
    }

    #[test]
    fn canonicalizes_json_args_and_matches_even_with_reordered_keys_or_changed_call_id() {
        let cache = ReplayCache::new();
        let calls_inserted = vec![(
            "call_1".to_string(),
            "read_file".to_string(),
            r#"{ "b": 2, "a": { "y": true, "x": 1 } }"#.to_string(),
        )];
        let entry = sample_state("step-by-step thought");
        cache.insert("checking file", &calls_inserted, entry.clone());

        // 键序与空格重排 + 文本末尾带空格依然通过主 turn_key 命中
        let calls_reordered = vec![(
            "call_1".to_string(),
            "read_file".to_string(),
            r#"{"a":{"x":1,"y":true},"b":2}"#.to_string(),
        )];
        assert_eq!(
            cache.lookup("checking file\n", &calls_reordered),
            Some(entry.clone())
        );

        // 客户端重写或丢失 call_id 时依然可通过工具签名兜底命中
        let calls_renamed_id = vec![(
            "call_rewritten".to_string(),
            "read_file".to_string(),
            r#"{"a":{"x":1,"y":true},"b":2}"#.to_string(),
        )];
        assert_eq!(cache.lookup("other text", &calls_renamed_id), Some(entry));
    }

    #[test]
    fn evicts_lru_when_entry_or_byte_limit_exceeded() {
        let cache = ReplayCache {
            store: Mutex::new(CacheStore {
                slots: HashMap::new(),
                total_bytes: 0,
            }),
            ttl: Duration::from_secs(60),
            max_entries: 2,
            max_bytes: MAX_BYTES,
        };
        cache.insert(
            "k1",
            &[],
            ProviderReplayState {
                provider_kind: "anthropic".into(),
                value: json!({"blocks": [{"type": "thinking"}]}),
            },
        );
        std::thread::sleep(Duration::from_millis(2));
        cache.insert("k2", &[], sample_state("b"));
        std::thread::sleep(Duration::from_millis(2));
        // 访问 k1 使其成为最近使用，k2 变成最久未访问
        assert!(cache.lookup("k1", &[]).is_some());
        std::thread::sleep(Duration::from_millis(2));
        cache.insert("k3", &[], sample_state("c"));

        assert!(cache.lookup("k1", &[]).is_some());
        assert!(cache.lookup("k2", &[]).is_none());
        assert!(cache.lookup("k3", &[]).is_some());
    }
}
