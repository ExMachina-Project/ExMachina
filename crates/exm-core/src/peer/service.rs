//! 用户侧同源观察/裁决入口。HTTP、控制台与通道分别验证可信用户身份；
//! project/session/run归属在此再次核对，模型工具不持有这些管理入口。
use super::*;
use crate::{types::Session, Core};
use anyhow::Result;

pub const PEER_HELP: &str = "/peer list | /peer show <runId> | /peer control <runId> <JSON> | /peer recover <runId> <revision>\ncontrol JSON: {\"expectedRevision\":1,\"command\":{\"action\":\"stop_run\"}}\n操作: stop_run / stop_instance(instanceId) / set_reporter(instanceId) / accept_task(taskId,expectedTaskRevision) / dispute_task(taskId,expectedTaskRevision,reason)。冲突后显式重读，提交未知不自动重放；recover只将无宿主旧运行标为中断，不恢复执行。\n项目写屏障核验: show读取projectWrite，先确认旧宿主和外部写者已静止，再control {\"expectedRevision\":<原版本>,\"command\":{\"action\":\"verify_project_write\",\"expectedEpoch\":<projectWrite.epoch>,\"actionDigest\":\"<projectWrite.actionDigest>\",\"writerQuiescent\":true,\"resolution\":\"confirmed_applied或confirmed_not_applied\",\"evidence\":\"只读/外部核验依据\"}}。核验不修改工具回执、不验收任务、不重跑、不恢复预算；存储提交未知时普通请求不能清闩。";

impl Core {
    fn peer_user_session(&self, workspace: &str, session_id: &str) -> Result<Session> {
        super::commands::user_session(&self.store, workspace, session_id)
    }
    pub fn peer_runs(&self, workspace: &str, session_id: &str) -> Result<Vec<PeerRunSummary>> {
        self.peer_user_session(workspace, session_id)?;
        Ok(PeerStore::open(self.store.clone())?
            .list(session_id)?
            .into_iter()
            .map(|run| run.summary())
            .collect())
    }
    pub fn peer_run(&self, workspace: &str, session_id: &str, run_id: &str) -> Result<PeerRunView> {
        self.peer_user_session(workspace, session_id)?;
        PeerStore::open(self.store.clone())?.view(session_id, run_id)
    }
}
