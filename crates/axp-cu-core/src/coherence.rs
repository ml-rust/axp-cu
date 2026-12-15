use serde::{Deserialize, Serialize};

/// Process currently holding or locking a target file resource.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceOwner {
    pub pid: u32,
    pub app: String,
    #[serde(default)]
    pub lock_file: Option<String>,
    #[serde(default)]
    pub cmdline: Vec<String>,
}

/// Strategy for synchronizing edits to a target file resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncStrategy {
    DirectDisk,
    CloseEditReopen,
    VisualFallback,
}

/// Observed filesystem, lock, and process ownership state for a file resource.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceState {
    pub path: String,
    pub exists: bool,
    pub size_bytes: u64,
    pub mtime_ns: u64,
    pub owners: Vec<ResourceOwner>,
    pub lock_files: Vec<String>,
    pub dirty_likely: bool,
    pub recommended_strategy: SyncStrategy,
    pub fallback_to_visual: bool,
}

/// Post-transaction verification metadata comparing before/after disk state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoherenceVerification {
    pub verified: bool,
    pub before_mtime_ns: u64,
    pub after_mtime_ns: u64,
    pub after_size_bytes: u64,
    pub reopened: bool,
    pub notes: String,
}

/// Normalizes a known desktop document application name to its app family.
#[must_use]
pub fn known_app_family(app: &str) -> Option<&'static str> {
    let trimmed = app.trim();
    if trimmed.eq_ignore_ascii_case("soffice.bin") {
        Some("soffice.bin")
    } else if trimmed.eq_ignore_ascii_case("gimp")
        || trimmed
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("gimp-"))
    {
        Some("gimp")
    } else if trimmed.eq_ignore_ascii_case("code") {
        Some("code")
    } else if trimmed.eq_ignore_ascii_case("gedit") {
        Some("gedit")
    } else if trimmed.eq_ignore_ascii_case("evince") {
        Some("evince")
    } else if trimmed.eq_ignore_ascii_case("chrome")
        || trimmed.eq_ignore_ascii_case("chromium")
        || trimmed.eq_ignore_ascii_case("chromium-browser")
        || trimmed.eq_ignore_ascii_case("google-chrome")
        || trimmed.eq_ignore_ascii_case("google-chrome-stable")
    {
        Some("chrome")
    } else {
        None
    }
}

/// Returns `true` when `app` is a supported desktop document application whose
/// close/reopen lifecycle can be managed safely.
#[must_use]
pub fn is_known_document_app(app: &str) -> bool {
    known_app_family(app).is_some()
}

/// Computes the safest synchronization strategy and whether visual fallback is
/// required given observed process owners and lock files.
#[must_use]
pub fn recommend_sync_strategy(
    owners: &[ResourceOwner],
    lock_files: &[String],
) -> (SyncStrategy, bool) {
    if owners.is_empty() {
        if lock_files.is_empty() {
            return (SyncStrategy::DirectDisk, false);
        }
        return (SyncStrategy::VisualFallback, true);
    }

    let mut family: Option<&'static str> = None;
    for owner in owners {
        let Some(app_family) = known_app_family(&owner.app) else {
            return (SyncStrategy::VisualFallback, true);
        };
        match family {
            None => family = Some(app_family),
            Some(existing) if existing == app_family => {}
            Some(_) => return (SyncStrategy::VisualFallback, true),
        }
    }

    (SyncStrategy::CloseEditReopen, false)
}

#[cfg(test)]
mod tests {
    use super::{ResourceOwner, SyncStrategy, recommend_sync_strategy};

    #[test]
    fn sync_strategy_defaults_safely() {
        // Unowned resource with no lock files -> DirectDisk.
        assert_eq!(
            recommend_sync_strategy(&[], &[]),
            (SyncStrategy::DirectDisk, false)
        );

        // Known document apps -> CloseEditReopen.
        for app in [
            "soffice.bin",
            "gimp",
            "gimp-2.10",
            "code",
            "gedit",
            "evince",
            "chrome",
            "chromium",
            "google-chrome",
        ] {
            let owners = vec![ResourceOwner {
                pid: 1001,
                app: app.to_string(),
                lock_file: None,
                cmdline: vec![app.to_string()],
            }];
            assert_eq!(
                recommend_sync_strategy(&owners, &[]),
                (SyncStrategy::CloseEditReopen, false),
                "expected CloseEditReopen for known app {app}"
            );
        }

        // Multiple processes from the same known app family -> CloseEditReopen.
        let same_family_owners = vec![
            ResourceOwner {
                pid: 1001,
                app: "code".to_string(),
                lock_file: None,
                cmdline: vec!["code".to_string()],
            },
            ResourceOwner {
                pid: 1002,
                app: "code".to_string(),
                lock_file: None,
                cmdline: vec!["code".to_string()],
            },
        ];
        assert_eq!(
            recommend_sync_strategy(&same_family_owners, &[]),
            (SyncStrategy::CloseEditReopen, false)
        );

        // Unknown owner -> VisualFallback.
        let unknown_owners = vec![ResourceOwner {
            pid: 2001,
            app: "custom_editor".to_string(),
            lock_file: None,
            cmdline: Vec::new(),
        }];
        assert_eq!(
            recommend_sync_strategy(&unknown_owners, &[]),
            (SyncStrategy::VisualFallback, true)
        );

        // Ambiguous mixed known owners -> VisualFallback.
        let mixed_owners = vec![
            ResourceOwner {
                pid: 3001,
                app: "soffice.bin".to_string(),
                lock_file: Some("/tmp/.~lock.book.xlsx#".to_string()),
                cmdline: vec!["soffice.bin".to_string()],
            },
            ResourceOwner {
                pid: 3002,
                app: "gedit".to_string(),
                lock_file: None,
                cmdline: vec!["gedit".to_string()],
            },
        ];
        assert_eq!(
            recommend_sync_strategy(&mixed_owners, &[]),
            (SyncStrategy::VisualFallback, true)
        );

        // Lock file present without an identified owner -> VisualFallback.
        let orphan_locks = vec!["/tmp/.notes.txt.swp".to_string()];
        assert_eq!(
            recommend_sync_strategy(&[], &orphan_locks),
            (SyncStrategy::VisualFallback, true)
        );
    }

    #[test]
    fn resource_owner_cmdline_defaults_and_roundtrips() {
        let without_cmdline: ResourceOwner =
            serde_json::from_str(r#"{"pid":10,"app":"chrome"}"#).expect("deserialize");
        assert!(without_cmdline.cmdline.is_empty());

        let with_cmdline: ResourceOwner = serde_json::from_str(
            r#"{"pid":10,"app":"chrome","cmdline":["/usr/bin/google-chrome","--remote-debugging-port=9222"]}"#,
        )
        .expect("deserialize with cmdline");
        assert_eq!(
            with_cmdline.cmdline,
            vec!["/usr/bin/google-chrome", "--remote-debugging-port=9222"]
        );
    }
}
