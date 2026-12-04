use super::{RpcError, Shared, lock};
use anyhow::{Result, ensure};
use std::{sync::Arc, time::Duration};
use tokio::time::{Instant, sleep, sleep_until};
use tokio_util::task::task_tracker::TaskTrackerToken;

pub(super) const DEFAULT_GRACE: Duration = Duration::from_secs(15);
pub(super) const MAX_GRACE: Duration = Duration::from_secs(60);

pub(super) fn validate_grace(grace: Duration) -> Result<()> {
    ensure!(grace <= MAX_GRACE, "Drain grace must be at most 60 seconds");
    Ok(())
}

pub(super) fn starts_operation(method: &str, action: Option<&str>) -> bool {
    match method {
        "cron.manage" => action.is_some_and(|action| action != "list"),
        "shell.exec"
        | "llm.oneshot"
        | "file.attach"
        | "cron.chat"
        | "session.create"
        | "catalog.session.set"
        | "catalog.session.delete"
        | "catalog.archive_inactive"
        | "catalog.bot.delete"
        | "session.archive"
        | "session.delete"
        | "session.compress"
        | "rollback.restore"
        | "profiles.create"
        | "projects.create"
        | "projects.update"
        | "projects.set_active"
        | "skills.reload"
        | "slash.exec"
        | "plugins.memory.sync"
        | "memory.provider.set"
        | "telegram.connect"
        | "telegram.send"
        | "messaging.profile.enrollment_begin"
        | "messaging.profile.enrollment_complete"
        | "messaging.profile.enable"
        | "messaging.profile.policy"
        | "messaging.profile.pair"
        | "messaging.profile.unpair"
        | "messaging.restore_route"
        | "messaging.bind_conversation"
        | "messaging.bind_provisioned_destination"
        | "messaging.wake_target"
        | "messaging.send"
        // Turns, approvals and session edits also write state; while draining they must be refused
        // like any other mutation rather than run untracked.
        | "session.mutate"
        | "session.title"
        | "session.rewind.preview"
        | "catalog.session.move_pin"
        | "session.handoff"
        | "room.handoff"
        | "provider.set"
        | "cron.trigger"
        | "groups.create"
        | "groups.delete"
        | "reload.mcp"
        | "display.install"
        | "free_tier.provision"
        | "free_tier.ack_notice"
        | "telegram.disconnect"
        | "skill.protect"
        | "skill.review.approve"
        | "skill.review.reject"
        | "skill.curator.pin"
        | "skill.curator.restore" => true,
        _ => false,
    }
}

impl Shared {
    pub(super) fn is_accepting_work(&self) -> bool {
        !self.admission_paused.is_cancelled() && !self.shutdown.is_cancelled()
    }

    pub(super) fn require_admission(&self) -> Result<(), RpcError> {
        if self.shutdown.is_cancelled() {
            return Err(RpcError::new(4001, "shutdown", "Gateway is shutting down"));
        }
        if self.admission_paused.is_cancelled() {
            return Err(RpcError::new(
                4001,
                "owner_draining",
                "Gateway is draining; retry after the profile restarts",
            ));
        }
        Ok(())
    }

    // Hold a permit until a previously accepted request has settled. Ledger
    // admission, scheduling and connectors track their own durable work.
    pub(super) fn admit_operation(&self) -> Result<TaskTrackerToken, RpcError> {
        let _admissions = lock(&self.admissions);
        self.require_admission()?;
        Ok(self.admitted_operations.token())
    }

    pub(super) fn fence_admission(&self) {
        let _admissions = lock(&self.admissions);
        self.admission_paused.cancel();
    }

    pub(super) fn stop_now(&self) {
        self.fence_admission();
        self.shutdown.cancel();
    }

    pub(super) fn start_drain(self: &Arc<Self>, grace: Duration) -> Result<Duration> {
        validate_grace(grace)?;
        let _admissions = lock(&self.admissions);
        if let Some(deadline) = self.drain_deadline.get() {
            return Ok(deadline.saturating_duration_since(Instant::now()));
        }
        ensure!(self.is_accepting_work(), "Gateway is already shutting down");
        let deadline = Instant::now() + grace;
        self.drain_deadline
            .set(deadline)
            .expect("deadline is set under the admission lock");
        self.admission_paused.cancel();
        let shared = self.clone();
        self.gateway_tasks.spawn(async move {
            tokio::select! {
                biased;
                _ = shared.shutdown.cancelled() => return,
                _ = sleep_until(deadline) => {},
                _ = shared.settle_admitted_work() => {},
            }
            shared.shutdown.cancel();
        });
        Ok(grace)
    }

    async fn settle_admitted_work(&self) {
        loop {
            let turns_running = lock(&self.turns).iter().any(|turn| !turn.is_finished());
            let approvals_pending = self
                .sessions
                .lock()
                .await
                .values()
                .any(|session| !lock(&session.view).approvals.is_empty());
            let webhooks_pending = !self.webhook_watches.lock().await.is_empty();
            if !turns_running
                && !approvals_pending
                && !webhooks_pending
                && self.admitted_operations.is_empty()
                && self.drain_scheduler_pending().is_ok_and(|busy| !busy)
                && !self.messaging.drain_pending().await
                && !self.telegram.drain_pending().await
            {
                return;
            }
            sleep(Duration::from_millis(40)).await;
        }
    }

    pub(super) fn readiness_snapshot(&self) -> super::readiness::Snapshot {
        self.readiness.snapshot(!self.is_accepting_work())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_mutating_method_is_admitted_before_it_runs() {
        // A method missing from the allowlist skips admit_operation, so while the gateway drains it
        // runs untracked and succeeds instead of being refused with "owner_draining". The list is
        // hand-kept, so pin the ones that write state and are easy to forget.
        let mutating = [
            "provider.set", "cron.trigger", "groups.create", "groups.delete",
            "reload.mcp", "display.install", "free_tier.provision", "free_tier.ack_notice",
            "telegram.disconnect", "skill.protect", "skill.review.approve", "skill.review.reject",
            "skill.curator.pin", "skill.curator.restore", "catalog.session.move_pin",
            "session.handoff", "room.handoff", "session.rewind.preview", "session.mutate",
            "session.title", "catalog.session.set", "catalog.session.delete",
        ];
        let missing: Vec<_> = mutating.iter().copied()
            .filter(|method| !starts_operation(method, None))
            .collect();
        assert!(missing.is_empty(), "these mutating methods are not admitted: {missing:?}");
        // Reads stay out, so a drain does not refuse a client that is only looking.
        for read in ["ping", "session.list", "session.history", "provider.get", "cron.manage", "skill.review.list"] {
            assert!(!starts_operation(read, None), "{read} is a read");
        }
        // Turn control must NOT be admitted: finishing or answering an in-flight turn is what a
        // drain waits for. drain_readiness.rs proves a retried prompt.submit and an old
        // approval.respond both succeed while the gateway drains.
        for control in ["prompt.submit", "prompt.cancel", "approval.respond", "session.interrupt"] {
            assert!(!starts_operation(control, None), "{control} must stay available while draining");
        }
        // cron.manage mutates only when it is not a list, which the action decides.
        assert!(!starts_operation("cron.manage", Some("list")));
        assert!(starts_operation("cron.manage", Some("create")));
    }
}
