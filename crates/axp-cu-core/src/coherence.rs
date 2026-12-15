use crate::error::{CuError, CuResult};
use serde::{Deserialize, Serialize};

/// Default shared timeout in milliseconds for postcondition readiness and verification polling.
pub const DEFAULT_POSTCONDITION_TIMEOUT_MS: u64 = 5_000;
/// Maximum permitted timeout in milliseconds for postcondition polling.
pub const MAX_POSTCONDITION_TIMEOUT_MS: u64 = 60_000;
/// Default polling interval in milliseconds between postcondition probe attempts.
pub const DEFAULT_POSTCONDITION_POLL_MS: u64 = 200;
/// Minimum permitted polling interval in milliseconds between postcondition probe attempts.
pub const MIN_POSTCONDITION_POLL_MS: u64 = 50;
/// Maximum permitted polling interval in milliseconds between postcondition probe attempts.
pub const MAX_POSTCONDITION_POLL_MS: u64 = 5_000;
/// Maximum UTF-8 byte length retained for captured postcondition stdout and stderr.
pub const MAX_POSTCONDITION_OUTPUT_BYTES: usize = 4_096;

/// Highest contiguous postcondition stage reached by a coherent mutation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompletionStage {
    /// Primary mutation command completed with exit code `0`.
    Applied,
    /// Target resource persisted on disk (or mutation has no target file path).
    Persisted,
    /// Mutation took effect (resource reopened and/or readiness probe succeeded).
    Effective,
    /// Postcondition verification probe exited with code `0`.
    Verified,
}

const fn default_postcondition_timeout_ms() -> u64 {
    DEFAULT_POSTCONDITION_TIMEOUT_MS
}

const fn default_postcondition_poll_ms() -> u64 {
    DEFAULT_POSTCONDITION_POLL_MS
}

/// App-agnostic shell probes and polling bounds for postcondition verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostconditionSpec {
    /// Optional shell command polled until exit `0` to verify the postcondition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_command: Option<String>,
    /// Optional shell command polled until exit `0` to confirm the mutation took effect.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readiness_command: Option<String>,
    /// Shared monotonic timeout in milliseconds across readiness and verification probes.
    #[serde(default = "default_postcondition_timeout_ms")]
    pub timeout_ms: u64,
    /// Delay in milliseconds between polling attempts.
    #[serde(default = "default_postcondition_poll_ms")]
    pub poll_interval_ms: u64,
}

impl Default for PostconditionSpec {
    fn default() -> Self {
        Self {
            verify_command: None,
            readiness_command: None,
            timeout_ms: DEFAULT_POSTCONDITION_TIMEOUT_MS,
            poll_interval_ms: DEFAULT_POSTCONDITION_POLL_MS,
        }
    }
}

impl PostconditionSpec {
    /// Validates optional probe commands and polling bounds.
    pub fn validate(&self) -> CuResult<()> {
        if self
            .verify_command
            .as_deref()
            .is_some_and(|cmd| cmd.trim().is_empty())
        {
            return Err(CuError::InvalidInput(
                "`verify_command` must not be empty".to_string(),
            ));
        }
        if self
            .readiness_command
            .as_deref()
            .is_some_and(|cmd| cmd.trim().is_empty())
        {
            return Err(CuError::InvalidInput(
                "`readiness_command` must not be empty".to_string(),
            ));
        }
        if self.timeout_ms == 0 || self.timeout_ms > MAX_POSTCONDITION_TIMEOUT_MS {
            return Err(CuError::InvalidInput(format!(
                "`timeout_ms` ({}) must be in 1..={MAX_POSTCONDITION_TIMEOUT_MS}",
                self.timeout_ms
            )));
        }
        if self.poll_interval_ms < MIN_POSTCONDITION_POLL_MS
            || self.poll_interval_ms > MAX_POSTCONDITION_POLL_MS
        {
            return Err(CuError::InvalidInput(format!(
                "`poll_interval_ms` ({}) must be in {MIN_POSTCONDITION_POLL_MS}..={MAX_POSTCONDITION_POLL_MS}",
                self.poll_interval_ms
            )));
        }
        Ok(())
    }
}

/// Structured 4-stage postcondition verification report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostconditionReport {
    /// Highest contiguous [`CompletionStage`] reached by the mutation.
    pub reached_stage: CompletionStage,
    /// Whether the primary mutation command succeeded.
    pub applied: bool,
    /// Whether the target resource persisted (or no target path was specified).
    pub persisted: bool,
    /// Whether the mutation took effect (reopen and/or readiness probe succeeded).
    pub effective: bool,
    /// Whether the verification probe exited with code `0`.
    pub verified: bool,
    /// Exit code of the final `verify_command` attempt, if it completed before timeout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_exit_code: Option<i32>,
    /// UTF-8-safe truncated stdout from the final `verify_command` attempt.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub verify_stdout: String,
    /// UTF-8-safe truncated stderr from the final `verify_command` attempt.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub verify_stderr: String,
    /// Total probe attempts executed across readiness and verification polling.
    pub attempts: u32,
    /// Elapsed wall-clock milliseconds spent running postcondition probes.
    pub elapsed_ms: u64,
}

impl PostconditionReport {
    /// Computes the highest contiguous [`CompletionStage`] reached given stage flags,
    /// assuming [`CompletionStage::Applied`] already succeeded.
    #[must_use]
    pub const fn compute_reached_stage(
        persisted: bool,
        effective: bool,
        verified: bool,
    ) -> CompletionStage {
        if !persisted {
            CompletionStage::Applied
        } else if !effective {
            CompletionStage::Persisted
        } else if !verified {
            CompletionStage::Effective
        } else {
            CompletionStage::Verified
        }
    }
}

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
    use crate::error::CuError;

    use super::{
        CompletionStage, DEFAULT_POSTCONDITION_POLL_MS, DEFAULT_POSTCONDITION_TIMEOUT_MS,
        MAX_POSTCONDITION_POLL_MS, MAX_POSTCONDITION_TIMEOUT_MS, MIN_POSTCONDITION_POLL_MS,
        PostconditionReport, PostconditionSpec, ResourceOwner, SyncStrategy,
        recommend_sync_strategy,
    };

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

    #[test]
    fn postcondition_spec_validate_checks_commands_and_bounds() {
        let default_spec = PostconditionSpec::default();
        assert_eq!(default_spec.timeout_ms, DEFAULT_POSTCONDITION_TIMEOUT_MS);
        assert_eq!(default_spec.poll_interval_ms, DEFAULT_POSTCONDITION_POLL_MS);
        default_spec.validate().expect("default spec is valid");

        let valid_bounds = PostconditionSpec {
            verify_command: Some("true".to_string()),
            readiness_command: Some("true".to_string()),
            timeout_ms: MAX_POSTCONDITION_TIMEOUT_MS,
            poll_interval_ms: MIN_POSTCONDITION_POLL_MS,
        };
        valid_bounds.validate().expect("boundary spec is valid");

        let max_poll = PostconditionSpec {
            timeout_ms: 1,
            poll_interval_ms: MAX_POSTCONDITION_POLL_MS,
            ..PostconditionSpec::default()
        };
        max_poll.validate().expect("max poll boundary is valid");

        for bad_cmd in ["", "   ", "\t\n"] {
            let bad_verify = PostconditionSpec {
                verify_command: Some(bad_cmd.to_string()),
                ..PostconditionSpec::default()
            };
            assert!(matches!(
                bad_verify.validate(),
                Err(CuError::InvalidInput(_))
            ));

            let bad_ready = PostconditionSpec {
                readiness_command: Some(bad_cmd.to_string()),
                ..PostconditionSpec::default()
            };
            assert!(matches!(
                bad_ready.validate(),
                Err(CuError::InvalidInput(_))
            ));
        }

        for bad_timeout in [0, MAX_POSTCONDITION_TIMEOUT_MS + 1] {
            let spec = PostconditionSpec {
                timeout_ms: bad_timeout,
                ..PostconditionSpec::default()
            };
            assert!(matches!(spec.validate(), Err(CuError::InvalidInput(_))));
        }

        for bad_poll in [MIN_POSTCONDITION_POLL_MS - 1, MAX_POSTCONDITION_POLL_MS + 1] {
            let spec = PostconditionSpec {
                poll_interval_ms: bad_poll,
                ..PostconditionSpec::default()
            };
            assert!(matches!(spec.validate(), Err(CuError::InvalidInput(_))));
        }
    }

    #[test]
    fn postcondition_compute_reached_stage_covers_all_combinations() {
        assert!(CompletionStage::Applied < CompletionStage::Persisted);
        assert!(CompletionStage::Persisted < CompletionStage::Effective);
        assert!(CompletionStage::Effective < CompletionStage::Verified);

        let cases = [
            (false, false, false, CompletionStage::Applied),
            (false, true, false, CompletionStage::Applied),
            (false, false, true, CompletionStage::Applied),
            (false, true, true, CompletionStage::Applied),
            (true, false, false, CompletionStage::Persisted),
            (true, false, true, CompletionStage::Persisted),
            (true, true, false, CompletionStage::Effective),
            (true, true, true, CompletionStage::Verified),
        ];

        for (persisted, effective, verified, expected) in cases {
            assert_eq!(
                PostconditionReport::compute_reached_stage(persisted, effective, verified),
                expected,
                "mismatch for persisted={persisted}, effective={effective}, verified={verified}"
            );
        }
    }
}
