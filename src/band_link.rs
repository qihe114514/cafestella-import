use std::collections::VecDeque;

pub const RESPONSE_TIMEOUT_MS: u64 = 3_000;
pub const BAND_10_CHUNK_LIMIT: usize = 4 * 1024;
const MAX_PENDING_IDS: usize = 8;

#[derive(Default)]
pub struct ResponseWatch {
    generation: u64,
    deadline_ms: Option<u128>,
    pending_ids: VecDeque<String>,
}

impl ResponseWatch {
    pub fn start(&mut self, now_ms: u128, request_id: &str) -> Option<u64> {
        if request_id.is_empty() {
            return None;
        }
        if !self.pending_ids.iter().any(|pending| pending == request_id) {
            if self.pending_ids.len() == MAX_PENDING_IDS {
                self.pending_ids.pop_front();
            }
            self.pending_ids.push_back(request_id.to_owned());
        }
        if self.deadline_ms.is_some() {
            return None;
        }
        Some(self.arm(now_ms))
    }

    fn arm(&mut self, now_ms: u128) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.deadline_ms = Some(now_ms + u128::from(RESPONSE_TIMEOUT_MS));
        self.generation
    }

    pub fn expired(&self, now_ms: u128) -> bool {
        self.deadline_ms.is_some_and(|deadline| now_ms >= deadline)
    }

    pub fn timer_is_due(&self, generation: u64, now_ms: u128) -> bool {
        self.generation == generation && self.expired(now_ms)
    }

    pub fn clear(&mut self) {
        self.deadline_ms = None;
        self.pending_ids.clear();
    }

    pub fn reply(&mut self, request_id: &str, now_ms: u128) -> (bool, Option<u64>) {
        let Some(index) = self
            .pending_ids
            .iter()
            .position(|pending| pending == request_id)
        else {
            return (false, None);
        };
        let was_expired = self.expired(now_ms);
        self.pending_ids.drain(..=index);
        if self.pending_ids.is_empty() {
            self.deadline_ms = None;
            (was_expired, None)
        } else {
            (was_expired, Some(self.arm(now_ms)))
        }
    }
}

pub fn transfer_caps(
    device_name: &str,
    max_chunk: usize,
    max_in_flight: Option<u64>,
) -> (usize, Option<u64>) {
    let name: String = device_name
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    let is_band_10 = [
        "小米手环10",
        "xiaomismartband10",
        "xiaomiband10",
        "mismartband10",
        "miband10",
    ]
    .iter()
    .filter_map(|prefix| name.strip_prefix(prefix))
    .any(|suffix| matches!(suffix, "" | "nfc" | "nfc版" | "陶瓷版"));
    if is_band_10 {
        let cap = if max_chunk == 6144 && max_in_flight == Some(1) {
            max_chunk
        } else {
            BAND_10_CHUNK_LIMIT
        };
        (max_chunk.min(cap), Some(1))
    } else {
        (max_chunk, max_in_flight)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_do_not_move_the_deadline_or_clear_the_notice() {
        let mut watch = ResponseWatch::default();
        assert!(!watch.expired(10_000));
        let first = watch.start(100, "ping-1").unwrap();
        assert_eq!(watch.start(2_900, "ping-2"), None);
        assert!(!watch.timer_is_due(first, 3_099));
        assert!(watch.timer_is_due(first, 3_100));
        assert_eq!(watch.start(3_500, "ping-2"), None);
        assert!(watch.expired(3_500));
    }

    #[test]
    fn a_reply_or_device_change_clears_the_notice_and_invalidates_old_timers() {
        let mut watch = ResponseWatch::default();
        let first = watch.start(10, "ping-1").unwrap();
        watch.clear();
        assert!(!watch.expired(4_000));
        assert_eq!(watch.reply("ping-1", 4_000), (false, None));
        let next = watch.start(4_000, "ping-2").unwrap();
        assert!(!watch.timer_is_due(first, 7_000));
        assert!(watch.timer_is_due(next, 7_000));
    }

    #[test]
    fn a_late_reply_recovers_the_link_but_newer_silent_work_can_time_out() {
        let mut watch = ResponseWatch::default();
        let first = watch.start(100, "ping-1").unwrap();
        assert_eq!(watch.start(3_400, "ping-2"), None);
        let (was_expired, next) = watch.reply("ping-1", 3_500);
        assert!(was_expired);
        assert!(!watch.expired(3_500));
        assert_eq!(watch.reply("ping-1", 3_600), (false, None));
        assert!(!watch.timer_is_due(first, 6_500));
        assert!(watch.timer_is_due(next.unwrap(), 6_500));
        assert_eq!(watch.reply("ping-2", 6_500), (true, None));
        assert!(!watch.expired(7_000));
    }

    #[test]
    fn band_10_caps_are_local_and_never_raise_the_band_limit() {
        for name in [
            "小米手环10 NFC版   ",
            "Xiaomi Smart Band 10",
            "Mi Band 10 NFC",
        ] {
            assert_eq!(transfer_caps(name, 8192, None), (4096, Some(1)));
            assert_eq!(transfer_caps(name, 8192, Some(1)), (4096, Some(1)));
            assert_eq!(transfer_caps(name, 6144, Some(1)), (6144, Some(1)));
            assert_eq!(transfer_caps(name, 2048, Some(4)), (2048, Some(1)));
        }
        for name in ["小米手环10 Pro", "小米手环11", "Xiaomi Watch S4"] {
            assert_eq!(transfer_caps(name, 16384, Some(3)), (16384, Some(3)));
        }
    }
}
