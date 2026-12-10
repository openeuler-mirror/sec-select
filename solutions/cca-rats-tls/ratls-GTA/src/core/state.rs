//! Shared lifecycle vocabulary and allowed transitions. Protocol I/O stays in each role's core module.
use anyhow::{Result, ensure};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerState {
    Handshaking,
    WaitingRequest,
    CollectingEvidence,
    WaitingFinished,
    ReceivingRequest,
    Forwarding,
    Completed,
    Rejected,
}
impl ServerState {
    pub fn transition(&mut self, next: Self) -> Result<()> {
        use ServerState::*;
        ensure!(
            matches!(
                (*self, next),
                (Handshaking, WaitingRequest)
                    | (WaitingRequest, CollectingEvidence)
                    | (CollectingEvidence, WaitingFinished)
                    | (WaitingFinished, ReceivingRequest)
                    | (ReceivingRequest, Forwarding)
                    | (Forwarding, Completed | Rejected)
                    | (Forwarding, ReceivingRequest)
                    | (ReceivingRequest, Completed)
            ),
            "invalid server transition: {self:?} -> {next:?}"
        );
        tracing::debug!(role = "server", from = ?self, to = ?next, "state transition");
        *self = next;
        Ok(())
    }
}
