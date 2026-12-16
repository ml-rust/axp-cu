//! Optional Chrome DevTools Protocol (CDP) browser automation plugin for `axp-cu`.
//!
//! Implements [`axp_cu_core::CuPlugin`] to provide `browser_tabs`,
//! `browser_navigate`, `browser_dom_snapshot`, `browser_click`,
//! `browser_type`, `browser_eval`, `browser_screenshot`, and `browser_wait`.

pub mod cdp;
pub mod plugin;
pub mod snapshot;
pub mod url_guard;

pub use cdp::{CdpSession, TargetInfo};
pub use plugin::BrowserPlugin;
pub use snapshot::{SHADOW_DOM_SNAPSHOT_JS, capture_dom_snapshot, prune_ax_tree};
pub use url_guard::{
    DEFAULT_CDP_URL, cdp_http_base, validate_cdp_url, validate_cdp_url_with_policy,
    validate_navigation_url,
};
