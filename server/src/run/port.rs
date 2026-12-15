//! Defines the channel boundary between a Run and its adapter.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use parking_lot::Mutex;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::model::RunId;

use super::{CheckpointHistory, RunCommand, RunEvent, RunHandle, RunPhaseControl};

/// 记录工具调用真正派发给客户端的时刻。
///
/// 工具轮开始时不代表每个调用都已出发：同文件的编辑会在服务端排队，前一个结算后
/// 才派发。超时窗口必须从实际派发算起，否则排在后面、自己只跑了几百毫秒的编辑也
/// 会被整轮起算的截止时间误判超时。
#[derive(Clone, Default)]
pub(crate) struct ToolStartTimes {
    starts: Arc<Mutex<HashMap<String, tokio::time::Instant>>>,
    timed_out: Arc<Mutex<HashSet<String>>>,
}

impl ToolStartTimes {
    pub(crate) fn mark(&self, call_id: &str) {
        self.starts
            .lock()
            .insert(call_id.to_owned(), tokio::time::Instant::now());
    }

    pub(crate) fn get(&self, call_id: &str) -> Option<tokio::time::Instant> {
        self.starts.lock().get(call_id).copied()
    }

    pub(crate) fn mark_timed_out(&self, call_id: &str) {
        self.timed_out.lock().insert(call_id.to_owned());
    }

    pub(crate) fn is_timed_out(&self, call_id: &str) -> bool {
        self.timed_out.lock().contains(call_id)
    }

    /// 工具轮的 call_id 只在轮内有效；不清掉上一轮的标记，跨轮复用同一 id 时
    /// 会拿到过期派发时刻（立刻超时）或把新一轮调用误判为已超时。
    pub(crate) fn clear(&self) {
        self.starts.lock().clear();
        self.timed_out.lock().clear();
    }
}

pub struct RunPort {
    pub commands: mpsc::UnboundedReceiver<RunCommand>,
    pub events: mpsc::Sender<RunEvent>,
    pub(crate) history: CheckpointHistory,
    pub(crate) tool_starts: ToolStartTimes,
    pub(crate) phase: RunPhaseControl,
}

pub struct RunSession {
    pub events: mpsc::Receiver<RunEvent>,
    pub(crate) history: CheckpointHistory,
}

pub fn channel(run_id: RunId, capacity: usize) -> (RunPort, RunSession, RunHandle) {
    let (commands_tx, commands_rx) = mpsc::unbounded_channel();
    let (events_tx, events_rx) = mpsc::channel(capacity);
    let phase = RunPhaseControl::new();
    let cancellation = CancellationToken::new();
    let history = CheckpointHistory::default();
    let tool_starts = ToolStartTimes::default();
    let handle = RunHandle::new(
        run_id,
        phase.clone(),
        commands_tx,
        tool_starts.clone(),
        cancellation.clone(),
    );
    (
        RunPort {
            commands: commands_rx,
            events: events_tx,
            history: history.clone(),
            tool_starts,
            phase,
        },
        RunSession {
            events: events_rx,
            history,
        },
        handle,
    )
}
