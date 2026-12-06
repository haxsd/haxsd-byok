//! Schedules background Tool work.
use std::collections::{HashMap, VecDeque};

use crate::{model::ToolCall, Error, Result};

use super::runtime::ExecContext;

#[derive(Default)]
pub(super) struct EditSchedule {
    paths: HashMap<String, EditPathQueue>,
    active_paths: HashMap<String, String>,
}

struct EditPathQueue {
    active_call_id: String,
    waiting: VecDeque<DeferredEdit>,
}

pub(super) struct DeferredEdit {
    pub call: ToolCall,
    pub message_index: usize,
    pub context: ExecContext,
}

impl EditSchedule {
    pub fn clear(&mut self) {
        self.paths.clear();
        self.active_paths.clear();
    }

    pub fn start_or_defer(&mut self, path: String, edit: DeferredEdit) -> Option<DeferredEdit> {
        if let Some(queue) = self.paths.get_mut(&path) {
            queue.waiting.push_back(edit);
            return None;
        }
        self.active_paths
            .insert(edit.call.call_id.clone(), path.clone());
        self.paths.insert(
            path,
            EditPathQueue {
                active_call_id: edit.call.call_id.clone(),
                waiting: VecDeque::new(),
            },
        );
        Some(edit)
    }

    pub fn cancel_waiting(&mut self, call_id: &str) -> bool {
        let mut removed = false;
        for queue in self.paths.values_mut() {
            let before = queue.waiting.len();
            queue.waiting.retain(|edit| edit.call.call_id != call_id);
            removed |= queue.waiting.len() != before;
        }
        removed
    }

    pub fn complete(
        &mut self,
        call_id: &str,
        mut skip: impl FnMut(&str) -> bool,
    ) -> Result<Option<DeferredEdit>> {
        let Some(path) = self.active_paths.remove(call_id) else {
            // 排队中就被结算的编辑：从队列里抹掉，否则它会在下一个编辑完成时被派发出去，
            // 而工具轮已经为它写过超时结果。
            self.cancel_waiting(call_id);
            return Ok(None);
        };
        let queue = self.paths.get_mut(&path).ok_or_else(|| {
            Error::Protocol(format!("active edit path disappeared for call {call_id}"))
        })?;
        if queue.active_call_id != call_id {
            return Err(Error::Protocol(format!(
                "edit path is active for {}, not {call_id}",
                queue.active_call_id
            )));
        }
        // 排队期间就被工具轮按超时结算的编辑：客户端不会为它回结果，派发出去也只能
        // 永远等——必须在这里跳过，否则它会占住这个文件的队首直到下一轮。
        while let Some(next) = queue.waiting.pop_front() {
            if skip(&next.call.call_id) {
                continue;
            }
            queue.active_call_id = next.call.call_id.clone();
            self.active_paths.insert(next.call.call_id.clone(), path);
            return Ok(Some(next));
        }
        self.paths.remove(&path);
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(call_id: &str) -> DeferredEdit {
        DeferredEdit {
            call: ToolCall {
                index: 0,
                call_id: call_id.into(),
                model_call_id: String::new(),
                name: "edit_file".into(),
                arguments_text: "{}".into(),
                arguments: serde_json::json!({}),
                argument_error: None,
            },
            message_index: 0,
            context: ExecContext::default(),
        }
    }

    #[test]
    fn finishing_the_last_edit_releases_the_path() {
        let mut schedule = EditSchedule::default();
        assert!(schedule
            .start_or_defer("a.rs".into(), edit("edit-1"))
            .is_some());
        assert!(schedule.complete("edit-1", |_| false).unwrap().is_none());
        assert!(schedule.paths.is_empty());
        assert!(schedule.active_paths.is_empty());
    }

    #[test]
    fn timed_out_waiting_edits_are_skipped_instead_of_blocking_the_queue() {
        let mut schedule = EditSchedule::default();
        assert!(schedule
            .start_or_defer("a.rs".into(), edit("edit-1"))
            .is_some());
        assert!(schedule
            .start_or_defer("a.rs".into(), edit("edit-2"))
            .is_none());
        assert!(schedule
            .start_or_defer("a.rs".into(), edit("edit-3"))
            .is_none());

        let next = schedule
            .complete("edit-1", |id| id == "edit-2")
            .unwrap()
            .expect("edit-3 must be dispatched");
        assert_eq!(next.call.call_id, "edit-3");
        assert_eq!(
            schedule.active_paths.get("edit-3").map(String::as_str),
            Some("a.rs")
        );

        assert!(schedule.complete("edit-3", |_| false).unwrap().is_none());
        assert!(schedule.paths.is_empty());
    }

    #[test]
    fn a_waiting_edit_settled_before_dispatch_leaves_the_queue() {
        let mut schedule = EditSchedule::default();
        assert!(schedule
            .start_or_defer("a.rs".into(), edit("edit-1"))
            .is_some());
        assert!(schedule
            .start_or_defer("a.rs".into(), edit("edit-2"))
            .is_none());

        // 工具轮已经为 edit-2 写了超时结果，它不会再收到客户端结果。
        assert!(schedule.complete("edit-2", |_| false).unwrap().is_none());
        assert!(schedule
            .paths
            .get("a.rs")
            .is_some_and(|queue| queue.waiting.is_empty()));

        assert!(schedule.complete("edit-1", |_| false).unwrap().is_none());
        assert!(schedule.paths.is_empty());
    }
}
