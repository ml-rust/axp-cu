//! Backend capability and OS permission diagnostic types.

use serde::{Deserialize, Serialize};

/// Status of an individual OS permission or runtime prerequisite.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionState {
    Granted,
    Denied,
    Unavailable,
    Unknown,
}

/// Diagnostic result for a single desktop permission or subsystem check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionCheck {
    pub state: PermissionState,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remediation: Option<String>,
}

impl PermissionCheck {
    /// Constructs a [`PermissionState::Granted`] check result.
    #[must_use]
    pub fn granted(detail: impl Into<String>) -> Self {
        Self {
            state: PermissionState::Granted,
            detail: detail.into(),
            remediation: None,
        }
    }

    /// Constructs a [`PermissionState::Denied`] check result with remediation guidance.
    #[must_use]
    pub fn denied(detail: impl Into<String>, remediation: impl Into<String>) -> Self {
        Self {
            state: PermissionState::Denied,
            detail: detail.into(),
            remediation: Some(remediation.into()),
        }
    }

    /// Constructs a [`PermissionState::Unavailable`] check result with remediation guidance.
    #[must_use]
    pub fn unavailable(detail: impl Into<String>, remediation: impl Into<String>) -> Self {
        Self {
            state: PermissionState::Unavailable,
            detail: detail.into(),
            remediation: Some(remediation.into()),
        }
    }

    /// Constructs a [`PermissionState::Unknown`] check result.
    #[must_use]
    pub fn unknown(detail: impl Into<String>) -> Self {
        Self {
            state: PermissionState::Unknown,
            detail: detail.into(),
            remediation: None,
        }
    }
}

/// Aggregated permission and readiness report for a computer-use backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionReport {
    pub host_os: String,
    pub backend: String,
    pub screen_capture: PermissionCheck,
    pub accessibility: PermissionCheck,
    pub input_injection: PermissionCheck,
    pub ready: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_check_constructors_populate_expected_fields() {
        let g = PermissionCheck::granted("ok");
        assert_eq!(g.state, PermissionState::Granted);
        assert_eq!(g.detail, "ok");
        assert_eq!(g.remediation, None);

        let d = PermissionCheck::denied("tcc blocked", "enable Screen Recording");
        assert_eq!(d.state, PermissionState::Denied);
        assert_eq!(d.detail, "tcc blocked");
        assert_eq!(d.remediation.as_deref(), Some("enable Screen Recording"));

        let u = PermissionCheck::unavailable("no display", "start Xvfb");
        assert_eq!(u.state, PermissionState::Unavailable);
        assert_eq!(u.detail, "no display");
        assert_eq!(u.remediation.as_deref(), Some("start Xvfb"));

        let unk = PermissionCheck::unknown("not probed");
        assert_eq!(unk.state, PermissionState::Unknown);
        assert_eq!(unk.detail, "not probed");
        assert_eq!(unk.remediation, None);
    }

    #[test]
    fn permission_report_round_trips_via_serde_json() {
        let report = PermissionReport {
            host_os: "macos".to_string(),
            backend: "macos".to_string(),
            screen_capture: PermissionCheck::granted("CGWindowListCreateImage ok"),
            accessibility: PermissionCheck::denied("AX disabled", "grant Accessibility"),
            input_injection: PermissionCheck::unavailable("headless", "attach display"),
            ready: false,
        };

        let json = serde_json::to_string(&report).expect("serialize");
        assert!(json.contains("\"granted\""));
        assert!(json.contains("\"denied\""));
        assert!(json.contains("\"unavailable\""));
        // remediation=None is omitted on granted check
        assert!(!json.contains("\"remediation\":null"));

        let decoded: PermissionReport = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(decoded, report);
    }
}
