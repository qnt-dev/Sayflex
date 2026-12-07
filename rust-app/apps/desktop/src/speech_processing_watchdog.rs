use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use rust_protocol::{SessionId, SpeechWorkerEvent};

const SPEECH_PROCESSING_TIMEOUT: Duration = Duration::from_secs(600);

#[derive(Default)]
pub(crate) struct SpeechProcessingWatchdog {
    local: Option<ActiveLocalInference>,
    waiting: HashMap<SessionId, LocalInferenceWait>,
    // Queued commands had no opportunity to run while the previous decode held the actor.
    local_available_at: Option<Instant>,
}

struct ActiveLocalInference {
    session_id: SessionId,
    last_advanced: Instant,
    sequence: u32,
}

enum LocalInferenceWait {
    Queued(Instant),
    Terminal(Instant),
}

impl SpeechProcessingWatchdog {
    pub(crate) fn observe(&mut self, event: &SpeechWorkerEvent, processing: bool, now: Instant) {
        match *event {
            SpeechWorkerEvent::LocalInferenceQueued { session_id }
                if processing && !self.is_active(session_id) =>
            {
                self.waiting
                    .entry(session_id)
                    .or_insert(LocalInferenceWait::Queued(now));
            }
            SpeechWorkerEvent::LocalInferenceStarted { session_id }
                if processing
                    && self.local.is_none()
                    && matches!(
                        self.waiting.get(&session_id),
                        Some(LocalInferenceWait::Queued(_))
                    ) =>
            {
                self.waiting.remove(&session_id);
                self.local = Some(ActiveLocalInference {
                    session_id,
                    last_advanced: now,
                    sequence: 0,
                });
            }
            SpeechWorkerEvent::LocalInferenceAdvanced {
                session_id,
                sequence,
            } if processing => {
                if let Some(local) = &mut self.local
                    && local.session_id == session_id
                    && sequence > local.sequence
                {
                    local.sequence = sequence;
                    local.last_advanced = now;
                }
            }
            SpeechWorkerEvent::LocalInferenceFinished { session_id }
                if self.is_active(session_id) =>
            {
                self.forget(session_id, now);
                if processing {
                    self.waiting
                        .insert(session_id, LocalInferenceWait::Terminal(now));
                }
            }
            _ => {}
        }
    }

    fn is_active(&self, session_id: SessionId) -> bool {
        self.local
            .as_ref()
            .is_some_and(|local| local.session_id == session_id)
    }

    pub(crate) fn forget(&mut self, session_id: SessionId, now: Instant) {
        self.waiting.remove(&session_id);
        if self.is_active(session_id) {
            self.local = None;
            self.local_available_at = Some(now);
        }
    }

    pub(crate) fn is_stalled(
        &self,
        released: impl IntoIterator<Item = (SessionId, Instant)>,
        now: Instant,
    ) -> bool {
        let expired = |started| now.saturating_duration_since(started) >= SPEECH_PROCESSING_TIMEOUT;
        self.local
            .as_ref()
            .is_some_and(|local| expired(local.last_advanced))
            || released.into_iter().any(|(session_id, released_at)| {
                if self.is_active(session_id) {
                    return false;
                }
                match self.waiting.get(&session_id) {
                    Some(LocalInferenceWait::Queued(queued_at)) => {
                        self.local.is_none()
                            && expired(
                                self.local_available_at.map_or(*queued_at, |available_at| {
                                    available_at.max(*queued_at)
                                }),
                            )
                    }
                    Some(LocalInferenceWait::Terminal(finished_at)) => expired(*finished_at),
                    None => expired(released_at),
                }
            })
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use rust_protocol::{SessionId, SpeechWorkerEvent};

    use super::SpeechProcessingWatchdog;

    fn start_local(watch: &mut SpeechProcessingWatchdog, session_id: SessionId, now: Instant) {
        watch.observe(
            &SpeechWorkerEvent::LocalInferenceQueued { session_id },
            true,
            now,
        );
        watch.observe(
            &SpeechWorkerEvent::LocalInferenceStarted { session_id },
            true,
            now,
        );
    }

    fn progress(
        watch: &mut SpeechProcessingWatchdog,
        session_id: SessionId,
        sequence: u32,
        now: Instant,
    ) {
        watch.observe(
            &SpeechWorkerEvent::LocalInferenceAdvanced {
                session_id,
                sequence,
            },
            true,
            now,
        );
    }

    #[test]
    fn advancing_decode_can_outlast_release_deadline_but_repeated_progress_cannot() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let id = SessionId::new();
        let mut watch = SpeechProcessingWatchdog::default();
        start_local(&mut watch, id, start);

        progress(&mut watch, id, 1, at(500));
        assert!(!watch.is_stalled([(id, start)], at(601)));

        progress(&mut watch, id, 2, at(900));
        progress(&mut watch, id, 2, at(1100));
        progress(&mut watch, id, 1, at(1200));
        progress(&mut watch, SessionId::new(), 3, at(1300));
        assert!(!watch.is_stalled([(id, start)], at(1499)));
        assert!(watch.is_stalled([(id, start)], at(1500)));
    }

    #[test]
    fn queued_local_waits_for_active_decode_and_history_has_its_own_deadline() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let active = SessionId::new();
        let queued = SessionId::new();
        let cloud = SessionId::new();
        let mut watch = SpeechProcessingWatchdog::default();
        start_local(&mut watch, active, start);
        watch.observe(
            &SpeechWorkerEvent::LocalInferenceQueued { session_id: queued },
            true,
            at(10),
        );
        progress(&mut watch, active, 1, at(500));

        assert!(!watch.is_stalled([(active, start), (queued, at(10))], at(700)));
        assert!(watch.is_stalled([(active, start), (cloud, at(10))], at(700)));

        watch.observe(
            &SpeechWorkerEvent::LocalInferenceFinished { session_id: active },
            true,
            at(1000),
        );
        assert!(!watch.is_stalled([(active, start), (queued, at(10))], at(1599)));
        assert!(watch.is_stalled([(active, start)], at(1600)));
        assert!(watch.is_stalled([(queued, at(10))], at(1600)));

        watch.observe(
            &SpeechWorkerEvent::LocalInferenceStarted { session_id: queued },
            true,
            at(1599),
        );
        assert!(watch.is_stalled([(active, start), (queued, at(10))], at(1600)));
    }

    #[test]
    fn unacknowledged_cancelled_and_finished_decodes_cannot_refresh_an_active_decode() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let active = SessionId::new();
        let cancelled = SessionId::new();
        let mut watch = SpeechProcessingWatchdog::default();
        start_local(&mut watch, active, start);

        watch.observe(
            &SpeechWorkerEvent::LocalInferenceAdvanced {
                session_id: active,
                sequence: 1,
            },
            false,
            at(500),
        );
        watch.observe(
            &SpeechWorkerEvent::LocalInferenceStarted {
                session_id: cancelled,
            },
            false,
            at(500),
        );
        assert!(watch.is_stalled([(active, start)], at(600)));

        watch.forget(active, at(600));
        start_local(&mut watch, cancelled, at(610));
        progress(&mut watch, active, 2, at(1100));
        assert!(watch.is_stalled([(cancelled, at(610))], at(1210)));
    }
}
