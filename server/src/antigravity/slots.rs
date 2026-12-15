//! Antigravity 模型槽位分配。
//!
//! 目录条目用 `MODEL_PLACEHOLDER_M<n>` 表示槽位；官方 proto 在 2.38.0 里暴露
//! `M0..M1650`（见逆向文档 `surfaces/cloudcode.md`）。分配结果必须稳定：
//! 同一个 wire id 重启后仍拿到同一个槽位，否则模型选择器会重排。

use std::collections::{BTreeMap, HashSet};

use serde_json::Value;

/// 已核实的槽位范围；注入从这里开始，避开原生目录已占用的低位槽。
pub const DEFAULT_SLOT_START: u32 = 334;
pub const DEFAULT_SLOT_END: u32 = 1_650;

/// 确定性的槽位分配器。
///
/// 槽位分配结果由服务层持久化到 `service_settings`，重启或刷新目录后保持稳定。
#[derive(Clone, Debug)]
pub struct SlotAllocator {
    start: u32,
    end: u32,
    assignments: BTreeMap<String, u32>,
}

impl SlotAllocator {
    pub fn new(start: u32, end: u32) -> Self {
        Self {
            start,
            end,
            assignments: BTreeMap::new(),
        }
    }

    pub fn from_assignments(start: u32, end: u32, saved: BTreeMap<String, u32>) -> Self {
        let mut assignments = BTreeMap::new();
        let mut seen_slots = HashSet::new();
        for (wire_id, slot) in saved {
            let wire_id = wire_id.trim();
            if wire_id.is_empty() || !(start..=end).contains(&slot) || !seen_slots.insert(slot) {
                continue;
            }
            assignments.insert(wire_id.to_owned(), slot);
        }
        Self {
            start,
            end,
            assignments,
        }
    }

    pub fn default_range() -> Self {
        Self::new(DEFAULT_SLOT_START, DEFAULT_SLOT_END)
    }

    /// 分配或复用 `wire_id` 的槽位。范围耗尽或已经被原生条目占用时返回 `None`。
    pub fn assign(&mut self, wire_id: &str, used: &HashSet<u32>) -> Option<u32> {
        let wire_id = wire_id.trim();
        if wire_id.is_empty() {
            return None;
        }
        if let Some(&slot) = self.assignments.get(wire_id) {
            if self.contains(slot) && !used.contains(&slot) {
                return Some(slot);
            }
        }
        let taken: HashSet<u32> = self.assignments.values().copied().collect();
        for slot in self.start..=self.end {
            if used.contains(&slot) || taken.contains(&slot) {
                continue;
            }
            self.assignments.insert(wire_id.to_owned(), slot);
            return Some(slot);
        }
        None
    }

    /// 清掉不再出现在目录里的 wire id，避免长期运行后槽位泄漏。
    pub fn release_unused(&mut self, live_wire_ids: &HashSet<String>) {
        self.assignments
            .retain(|wire_id, _| live_wire_ids.contains(wire_id));
    }

    pub fn get(&self, wire_id: &str) -> Option<u32> {
        self.assignments.get(wire_id.trim()).copied()
    }

    pub fn snapshot(&self) -> &BTreeMap<String, u32> {
        &self.assignments
    }

    fn contains(&self, slot: u32) -> bool {
        (self.start..=self.end).contains(&slot)
    }
}

/// 收集目录里已被原生条目占用的槽位。
pub fn used_slots(models: &Value) -> HashSet<u32> {
    let mut out = HashSet::new();
    let Some(map) = models.as_object() else {
        return out;
    };
    for entry in map.values() {
        if let Some(slot) = entry
            .get("model")
            .and_then(Value::as_str)
            .and_then(parse_slot)
        {
            out.insert(slot);
        }
    }
    out
}

pub fn parse_slot(raw: &str) -> Option<u32> {
    raw.strip_prefix("MODEL_PLACEHOLDER_M")
        .and_then(|number| number.parse().ok())
}

pub fn slot_name(slot: u32) -> String {
    format!("MODEL_PLACEHOLDER_M{slot}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reuses_assignments_and_skips_used_slots() {
        let mut allocator = SlotAllocator::new(334, 336);
        let empty = HashSet::new();
        assert_eq!(allocator.assign("a", &empty), Some(334));
        assert_eq!(allocator.assign("b", &empty), Some(335));
        assert_eq!(allocator.assign("a", &empty), Some(334));

        let used = HashSet::from([335]);
        assert_eq!(allocator.assign("c", &used), Some(336));
        assert_eq!(allocator.assign("d", &used), None);
    }

    #[test]
    fn releases_wire_ids_that_left_the_catalog() {
        let mut allocator = SlotAllocator::new(334, 336);
        let empty = HashSet::new();
        allocator.assign("a", &empty);
        allocator.assign("b", &empty);
        allocator.release_unused(&HashSet::from(["b".to_owned()]));
        assert_eq!(allocator.get("a"), None);
        assert_eq!(allocator.get("b"), Some(335));
        allocator.assign("c", &empty);
        assert_eq!(allocator.get("c"), Some(334));

        let restored = SlotAllocator::from_assignments(
            334,
            336,
            BTreeMap::from([
                ("b".into(), 335),
                ("bad_range".into(), 10),
                ("dup".into(), 335),
            ]),
        );
        assert_eq!(restored.get("b"), Some(335));
        assert_eq!(restored.get("bad_range"), None);
        assert_eq!(restored.get("dup"), None);
    }

    #[test]
    fn collects_slots_from_native_entries() {
        let models = serde_json::json!({
            "native-a": { "model": "MODEL_PLACEHOLDER_M5" },
            "native-b": { "model": "not-a-slot" },
            "native-c": {}
        });
        assert_eq!(used_slots(&models), HashSet::from([5]));
        assert_eq!(parse_slot("MODEL_PLACEHOLDER_M1650"), Some(1_650));
        assert_eq!(slot_name(334), "MODEL_PLACEHOLDER_M334");
    }
}
