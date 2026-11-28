//! G6 multi-rank handoff model (Track C phase 1). Offline state machine only.

/// Rank lifecycle during migration (subset of Ceph MDS states).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RankState {
    Stopped,
    Starting,
    UpActive,
    DrainExporting,
    HandoffPeer,
    Stopping,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoffEvent {
    StartExport,
    ExportDone,
    PeerActive,
    ImportDone,
    StopAck,
}

/// Legal transitions. Illegal edges return `None`.
pub fn transition(state: RankState, event: HandoffEvent) -> Option<RankState> {
    use HandoffEvent::*;
    use RankState::*;
    Some(match (state, event) {
        (Stopped, StartExport) => Starting,
        (Starting, PeerActive) => UpActive,
        (UpActive, StartExport) => DrainExporting,
        (DrainExporting, ExportDone) => HandoffPeer,
        (HandoffPeer, ImportDone) => UpActive,
        (DrainExporting, StopAck) => Stopping,
        (Stopping, StopAck) => Stopped,
        (HandoffPeer, StopAck) => Stopping,
        _ => return None,
    })
}

/// During handoff, exactly one rank may authorize namespace mutations.
pub fn authoritative_for_mutations(state: RankState) -> bool {
    matches!(state, RankState::UpActive)
}

/// States where a crash must not leave two ranks authoritative (G6 proof sketch).
pub fn dual_authority_risk(state: RankState) -> bool {
    matches!(
        state,
        RankState::DrainExporting | RankState::HandoffPeer | RankState::Stopping
    )
}

/// Every legal transition and whether a crash there requires recovery before serving.
pub fn crash_sensitivity(state: RankState, event: HandoffEvent) -> Option<bool> {
    let next = transition(state, event)?;
    Some(dual_authority_risk(state) || dual_authority_risk(next))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_cycle_returns_to_active() {
        let s0 = RankState::UpActive;
        let s1 = transition(s0, HandoffEvent::StartExport).unwrap();
        assert_eq!(s1, RankState::DrainExporting);
        assert!(!authoritative_for_mutations(s1));
        let s2 = transition(s1, HandoffEvent::ExportDone).unwrap();
        let s3 = transition(s2, HandoffEvent::ImportDone).unwrap();
        assert_eq!(s3, RankState::UpActive);
        assert!(authoritative_for_mutations(s3));
    }

    #[test]
    fn illegal_export_from_stopped() {
        assert!(transition(RankState::Stopped, HandoffEvent::ExportDone).is_none());
    }

    #[test]
    fn stop_from_draining() {
        let s = transition(RankState::DrainExporting, HandoffEvent::StopAck).unwrap();
        assert_eq!(s, RankState::Stopping);
        let s = transition(s, HandoffEvent::StopAck).unwrap();
        assert_eq!(s, RankState::Stopped);
    }

    #[test]
    fn crash_matrix_marks_handoff_states() {
        assert!(dual_authority_risk(RankState::DrainExporting));
        assert!(!dual_authority_risk(RankState::UpActive));
        assert_eq!(
            crash_sensitivity(RankState::UpActive, HandoffEvent::StartExport),
            Some(true)
        );
        assert_eq!(
            crash_sensitivity(RankState::DrainExporting, HandoffEvent::ExportDone),
            Some(true)
        );
    }

    #[test]
    fn all_enum_pairs_transition_or_reject() {
        use HandoffEvent::*;
        use RankState::*;
        for state in [
            Stopped,
            Starting,
            UpActive,
            DrainExporting,
            HandoffPeer,
            Stopping,
        ] {
            for event in [StartExport, ExportDone, PeerActive, ImportDone, StopAck] {
                let _ = transition(state, event);
            }
        }
    }
}
