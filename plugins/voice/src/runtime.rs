//! Shared runtime initialization helpers for `axp-cu-plugin-voice`.

use axp_cu_core::{CuError, CuResult};
use numr::runtime::wgpu::{WgpuClient, WgpuDevice, WgpuError};

/// Probes WebGPU device 0 without panicking when no adapter is present.
///
/// Returns `Ok(None)` on `WgpuError::NoAdapter`, and propagates other backend
/// errors as [`CuError::Backend`].
pub(crate) fn try_wgpu_device() -> CuResult<Option<(WgpuDevice, WgpuClient)>> {
    let device = WgpuDevice::new(0);
    match WgpuClient::new(device.clone()) {
        Ok(client) => Ok(Some((device, client))),
        Err(WgpuError::NoAdapter) => Ok(None),
        Err(e) => Err(CuError::Backend(format!(
            "wgpu device initialization failed: {e}"
        ))),
    }
}
