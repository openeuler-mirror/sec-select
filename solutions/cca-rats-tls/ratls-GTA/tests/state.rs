use ratls::core::state::ServerState;

#[test]
fn server_cannot_receive_data_before_finished_or_restart_after_rejection() {
    let mut state = ServerState::WaitingRequest;
    assert!(state.transition(ServerState::ReceivingRequest).is_err());
    state.transition(ServerState::CollectingEvidence).unwrap();
    assert!(state.transition(ServerState::ReceivingRequest).is_err());
    state.transition(ServerState::WaitingFinished).unwrap();
    state.transition(ServerState::ReceivingRequest).unwrap();
    state.transition(ServerState::Forwarding).unwrap();
    state.transition(ServerState::Rejected).unwrap();
    assert!(state.transition(ServerState::WaitingRequest).is_err());
}
