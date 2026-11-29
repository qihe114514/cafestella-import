use crate::band_link::RESPONSE_TIMEOUT_MS;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Starting,
    Sending { replied: bool },
    Waiting { deadline: u128 },
    Finished,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ProbeResult {
    Pending,
    Ready,
    TimedOut,
}

pub struct PanelProbe {
    pub id: String,
    pub session: u64,
    pub reply_type: &'static str,
    phase: Phase,
}

impl PanelProbe {
    pub fn reply_type(
        legacy: bool,
        hello_session: Option<u64>,
        session: u64,
        supports_ping: bool,
    ) -> &'static str {
        if legacy || hello_session != Some(session) || !supports_ping {
            "stella.pack.list"
        } else {
            "stella.app.pong"
        }
    }

    pub fn new(id: String, session: u64, reply_type: &'static str) -> Self {
        Self {
            id,
            session,
            reply_type,
            phase: Phase::Starting,
        }
    }

    pub fn start_send(&mut self) -> bool {
        if self.phase != Phase::Starting {
            return false;
        }
        self.phase = Phase::Sending { replied: false };
        true
    }

    pub fn sent(&mut self, now: u128) -> ProbeResult {
        match self.phase {
            Phase::Sending { replied: true } => self.finish(ProbeResult::Ready),
            Phase::Sending { replied: false } => {
                self.phase = Phase::Waiting {
                    deadline: now + u128::from(RESPONSE_TIMEOUT_MS),
                };
                ProbeResult::Pending
            }
            _ => ProbeResult::Pending,
        }
    }

    pub fn reply(&mut self, session: u64, id: &str, reply_type: &str, now: u128) -> ProbeResult {
        if self.session != session || self.id != id || self.reply_type != reply_type {
            return ProbeResult::Pending;
        }
        match self.phase {
            Phase::Sending { .. } => {
                self.phase = Phase::Sending { replied: true };
                ProbeResult::Pending
            }
            Phase::Waiting { deadline } => self.finish(if now < deadline {
                ProbeResult::Ready
            } else {
                ProbeResult::TimedOut
            }),
            _ => ProbeResult::Pending,
        }
    }

    pub fn timeout(&mut self, id: &str) -> ProbeResult {
        if self.id == id && matches!(self.phase, Phase::Waiting { .. }) {
            return self.finish(ProbeResult::TimedOut);
        }
        ProbeResult::Pending
    }

    fn finish(&mut self, result: ProbeResult) -> ProbeResult {
        self.phase = Phase::Finished;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PONG: &str = "stella.app.pong";

    #[test]
    fn early_reply_waits_for_send_success_and_only_opens_once() {
        let mut probe = PanelProbe::new("panel-1".into(), 7, PONG);
        assert_eq!(probe.reply(7, "panel-1", PONG, 1), ProbeResult::Pending);
        assert!(probe.start_send());
        assert!(!probe.start_send());
        assert_eq!(probe.reply(7, "panel-1", PONG, 2), ProbeResult::Pending);
        assert_eq!(probe.timeout("panel-1"), ProbeResult::Pending);
        assert_eq!(probe.sent(10_000), ProbeResult::Ready);
        assert_eq!(
            probe.reply(7, "panel-1", PONG, 10_001),
            ProbeResult::Pending
        );
    }

    #[test]
    fn only_current_probe_session_id_and_reply_type_match() {
        let mut probe = PanelProbe::new("panel-2".into(), 8, PONG);
        assert!(probe.start_send());
        assert_eq!(probe.sent(20_000), ProbeResult::Pending);
        assert_eq!(probe.timeout("panel-1"), ProbeResult::Pending);
        assert_eq!(
            probe.reply(7, "panel-2", PONG, 20_001),
            ProbeResult::Pending
        );
        assert_eq!(
            probe.reply(8, "panel-1", PONG, 20_001),
            ProbeResult::Pending
        );
        assert_eq!(
            probe.reply(8, "panel-2", "stella.pack.list", 20_001),
            ProbeResult::Pending
        );
        assert_eq!(probe.reply(8, "panel-2", PONG, 22_999), ProbeResult::Ready);
    }

    #[test]
    fn cold_start_uses_the_reply_supported_by_older_watch_apps() {
        let kind = PanelProbe::reply_type(false, None, 9, false);
        assert_eq!(kind, "stella.pack.list");
        assert_eq!(PanelProbe::reply_type(false, Some(8), 9, true), kind);
        assert_eq!(PanelProbe::reply_type(true, Some(9), 9, true), kind);
        assert_eq!(PanelProbe::reply_type(false, Some(9), 9, true), PONG);

        let mut probe = PanelProbe::new("panel-legacy".into(), 9, kind);
        assert!(probe.start_send());
        assert_eq!(probe.sent(1_000), ProbeResult::Pending);
        assert_eq!(
            probe.reply(9, "panel-legacy", kind, 1_010),
            ProbeResult::Ready
        );
        assert_eq!(
            probe.reply(9, "panel-legacy", kind, 1_011),
            ProbeResult::Pending
        );
    }

    #[test]
    fn timeout_starts_at_send_success_and_never_allows_a_late_reply() {
        let mut probe = PanelProbe::new("panel-3".into(), 8, PONG);
        assert!(probe.start_send());
        assert_eq!(probe.timeout("panel-3"), ProbeResult::Pending);
        assert_eq!(probe.sent(90_000), ProbeResult::Pending);
        assert_eq!(
            probe.reply(8, "panel-3", PONG, 93_000),
            ProbeResult::TimedOut
        );
        assert_eq!(
            probe.reply(8, "panel-3", PONG, 93_001),
            ProbeResult::Pending
        );

        let mut retry = PanelProbe::new("panel-4".into(), 8, PONG);
        assert!(retry.start_send());
        assert_eq!(retry.sent(94_000), ProbeResult::Pending);
        assert_eq!(retry.timeout("panel-4"), ProbeResult::TimedOut);
        assert_eq!(
            retry.reply(8, "panel-4", PONG, 97_001),
            ProbeResult::Pending
        );
    }
}
