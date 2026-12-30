//! 热更新可以替换整个编排器。按连结共享撤销信号，使仍持有旧编排器的轮次也能及时停止。
use super::{ExmConfig, LinkTarget};
use anyhow::{ensure, Context, Result};
use std::{collections::HashMap, future::Future};
use tokio::sync::watch;

#[derive(Clone)]
pub(crate) struct LinkLeases(HashMap<String, watch::Sender<bool>>);

impl LinkLeases {
    pub(crate) fn new(links: &[LinkTarget]) -> Self {
        Self(
            links
                .iter()
                .filter(|link| link.enabled)
                .map(|link| (link.id.clone(), watch::channel(false).0))
                .collect(),
        )
    }

    /// 只有完全相同的授权才能延续。即使新配置发布结果未知，也不重新开放已撤销的旧请求。
    pub(crate) fn renew(&self, before: &ExmConfig, after: &ExmConfig) -> Self {
        let mut next = Self::new(&after.nexus.links);
        let same_policy = before.workspace_root == after.workspace_root
            && before.experiments.context_pruning == after.experiments.context_pruning
            && before.experiments.instruction_memory == after.experiments.instruction_memory;
        for (id, gate) in &self.0 {
            if same_policy
                && !*gate.borrow()
                && before.nexus.links.iter().find(|l| &l.id == id)
                    == after.nexus.links.iter().find(|l| &l.id == id)
            {
                next.0.insert(id.clone(), gate.clone());
            } else {
                gate.send_replace(true);
            }
        }
        next
    }

    pub(crate) fn check(&self, id: &str) -> Result<()> {
        ensure!(
            self.0.get(id).is_some_and(|gate| !*gate.borrow()),
            "智能连结已停用或设置已变化，请核验原会话"
        );
        Ok(())
    }

    pub(crate) async fn run<T>(
        &self,
        id: &str,
        request: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let mut revoked = self.0.get(id).context("智能连结已停用")?.subscribe();
        self.check(id)?;
        let result = tokio::select! {
            biased;
            _ = revoked.wait_for(|stopped| *stopped) => anyhow::bail!("智能连结已停用或设置已变化，本次执行已停止"),
            result = request => result,
        };
        self.check(id)?;
        result
    }
}
