use std::collections::BTreeMap;

#[derive(Default, Clone, serde::Deserialize, serde::Serialize)]
#[serde(transparent)]
pub struct InstallChecks(BTreeMap<String, String>);

impl InstallChecks {
    pub fn wait_for(&mut self, device: &str, pack: &str) {
        self.0.insert(device.into(), pack.into());
    }

    pub fn pending(&self, device: &str) -> Option<String> {
        self.0.get(device).cloned()
    }

    pub fn may_push(&self, device: &str, pack: &str, retry_allowed: bool) -> bool {
        self.0
            .get(device)
            .is_none_or(|pending| retry_allowed && pending == pack)
    }

    pub fn confirmed(&mut self, device: &str, pack: &str) {
        if self.0.get(device).is_some_and(|id| id == pack) {
            self.0.remove(device);
        }
    }
}

pub fn can_connect(current: &str, next: &str, transfer_exists: bool) -> bool {
    !transfer_exists || current == next
}

pub fn compatible_checkpoint(
    local_id: &str,
    local_bytes: usize,
    pending_id: &str,
    pending_bytes: usize,
) -> bool {
    local_bytes > 0 && local_id == pending_id && local_bytes == pending_bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unconfirmed_install_survives_restart_and_device_change() {
        let mut checks = InstallChecks::default();
        checks.wait_for("band-a", "route-a");
        let mut restored: InstallChecks =
            serde_json::from_str(&serde_json::to_string(&checks).unwrap()).unwrap();
        restored.confirmed("band-b", "route-a");
        restored.confirmed("band-a", "route-b");
        assert_eq!(restored.pending("band-a").as_deref(), Some("route-a"));
        assert_eq!(restored.pending("band-b"), None);
        restored.confirmed("band-a", "route-a");
        assert_eq!(restored.pending("band-a"), None);
    }

    #[test]
    fn in_progress_transfer_cannot_move_to_a_different_device() {
        assert!(!can_connect("band-a", "band-b", true));
        assert!(can_connect("band-a", "band-a", true));
        assert!(can_connect("band-a", "band-b", false));
    }

    #[test]
    fn failed_repair_never_unlocks_a_different_pack() {
        let mut checks = InstallChecks::default();
        checks.wait_for("band", "A");
        assert!(!checks.may_push("band", "B", false));
        assert!(checks.may_push("band", "A", true));
        assert!(!checks.may_push("band", "B", true));
        checks.confirmed("band", "B");
        assert!(!checks.may_push("band", "B", true));
        checks.confirmed("band", "A");
        assert!(checks.may_push("band", "B", false));
    }

    #[test]
    fn auto_resume_requires_the_same_identity_and_unpacked_length() {
        assert!(!compatible_checkpoint("route", 9, "route", 8));
        assert!(!compatible_checkpoint("other", 8, "route", 8));
        assert!(compatible_checkpoint("route", 8, "route", 8));
    }
}
