//! Defines the channel boundary between a Run and its adapter.

use std::{collections::HashMap, sync::Arc};

use parking_lot::Mutex;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::model::RunId;

use super::{RunCommand, RunEvent, RunHandle, RunPhaseControl};

/// 记录工具调用真正派发给客户端的时刻。
///
/// 工具轮开始时不代表每个调用都已出发：同文件的编辑会在服务端排队，前一个结算后
/// 才派发。超时窗口必须从实际派发算起，否则排在后面、自己只跑了几百毫秒的编辑也
/// 会被整轮起算的截止时间误判超时。
#[derive(Clone, Default)]
pub(crate) struct ToolStartTimes {
    starts: Arc<Mutex<HashMap<String, tokio::time::Instant>>>,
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
}

pub struct RunPort {
    pub commands: mpsc::UnboundedReceiver<RunCommand>,
    pub events: mpsc::Sender<RunEvent>,
    pub(crate) tool_starts: ToolStartTimes,
    pub(crate) phase: RunPhaseControl,
}

pub struct RunSession {
    pub events: mpsc::Receiver<RunEvent>,
}

pub fn channel(run_id: RunId, capacity: usize) -> (RunPort, RunSession, RunHandle) {
    let (commands_tx, commands_rx) = mpsc::unbounded_channel();
    let (events_tx, events_rx) = mpsc::channel(capacity);
    let phase = RunPhaseControl::new();
    let cancellation = CancellationToken::new();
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
            tool_starts,
            phase,
        },
        RunSession { events: events_rx },
        handle,
    )
}
