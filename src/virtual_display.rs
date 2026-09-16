//! Lifetime management for the LanFlow indirect display software device.
//!
//! The actual monitor is exposed by the companion UMDF/IddCx driver in
//! `driver/lanflow-idd`. Rust owns only the software-device handle: creating
//! it makes Windows load the driver and closing it removes the temporary
//! monitor again.

use log::{info, warn};
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use windows_sys::Win32::Devices::Enumeration::Pnp::{
    HSWDEVICE, SW_DEVICE_CREATE_INFO, SWDeviceCapabilitiesDriverRequired,
    SWDeviceCapabilitiesRemovable, SWDeviceCapabilitiesSilentInstall, SwDeviceClose,
    SwDeviceCreate,
};
use windows_sys::core::{HRESULT, PCWSTR};

const ENUMERATOR_NAME: &str = "LanFlowVirtualDisplay";
const PARENT_DEVICE: &str = "HTREE\\ROOT\\0";
const DEVICE_INSTANCE_ID: &str = "LanFlowVirtualDisplay";
const DEVICE_DESCRIPTION: &str = "LanFlow Virtual Display";
const CREATE_TIMEOUT: Duration = Duration::from_secs(10);

struct CreateCallbackState {
    result: Mutex<Option<SyncSender<Result<(), HRESULT>>>>,
}

unsafe extern "system" fn on_device_created(
    _device: HSWDEVICE,
    result: HRESULT,
    context: *const c_void,
    _instance_id: PCWSTR,
) {
    if context.is_null() {
        return;
    }

    // SwDeviceCreate owns no Rust data. The extra Arc reference passed as the
    // callback context keeps this state alive even if the callback is delayed
    // beyond the synchronous start call.
    let state = unsafe { Arc::from_raw(context.cast::<CreateCallbackState>()) };
    if let Ok(mut sender) = state.result.lock() {
        if let Some(sender) = sender.take() {
            let _ = sender.send(if result >= 0 { Ok(()) } else { Err(result) });
        }
    }
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

fn multi_string(value: &str) -> Vec<u16> {
    value
        .encode_utf16()
        .chain(std::iter::once(0))
        .chain(std::iter::once(0))
        .collect()
}

fn format_hresult(result: HRESULT) -> String {
    format!("0x{:08X}", result as u32)
}

/// Owns one temporary LanFlow virtual-display software device.
pub struct VirtualDisplayManager {
    handle: Mutex<Option<usize>>,
}

impl VirtualDisplayManager {
    /// Try to create the virtual display device.
    ///
    /// A missing driver is deliberately non-fatal during the migration phase:
    /// physical-monitor remote control continues to work, while the log tells
    /// the user exactly why the virtual monitor is absent.
    pub fn start() -> Arc<Self> {
        let build_disabled = option_env!("LANFLOW_NO_VIRTUAL_DISPLAY").is_some();
        let runtime_disabled = std::env::var("LANFLOW_DISABLE_VIRTUAL_DISPLAY")
            .ok()
            .as_deref()
            == Some("1");
        if build_disabled || runtime_disabled {
            let reason = if build_disabled {
                "build flag LANFLOW_NO_VIRTUAL_DISPLAY"
            } else {
                "LANFLOW_DISABLE_VIRTUAL_DISPLAY=1"
            };
            info!("LanFlow virtual display disabled by {reason}");
            return Arc::new(Self {
                handle: Mutex::new(None),
            });
        }

        match Self::create_device() {
            Ok(handle) => {
                info!("LanFlow virtual display software device created");
                Arc::new(Self {
                    handle: Mutex::new(Some(handle as usize)),
                })
            }
            Err(error) => {
                warn!("LanFlow virtual display unavailable: {error}");
                Arc::new(Self {
                    handle: Mutex::new(None),
                })
            }
        }
    }

    /// Close the software device immediately. This is idempotent so the
    /// server can explicitly close it before dropping its shared state, while
    /// `Drop` remains a safety net for other shutdown paths.
    pub fn close(&self) {
        let handle = self.handle.lock().ok().and_then(|mut slot| slot.take());
        let Some(handle) = handle else {
            return;
        };
        info!("Removing LanFlow virtual display");
        unsafe { SwDeviceClose(handle as HSWDEVICE) };
    }

    fn create_device() -> Result<HSWDEVICE, String> {
        let enumerator = wide(ENUMERATOR_NAME);
        let parent = wide(PARENT_DEVICE);
        let instance_id = wide(DEVICE_INSTANCE_ID);
        let hardware_ids = multi_string(DEVICE_INSTANCE_ID);
        let compatible_ids = multi_string(DEVICE_INSTANCE_ID);
        let description = wide(DEVICE_DESCRIPTION);
        let (sender, receiver): (
            SyncSender<Result<(), HRESULT>>,
            Receiver<Result<(), HRESULT>>,
        ) = mpsc::sync_channel(1);
        let callback_state = Arc::new(CreateCallbackState {
            result: Mutex::new(Some(sender)),
        });
        let callback_context = Arc::into_raw(Arc::clone(&callback_state)).cast::<c_void>();
        let create_info = SW_DEVICE_CREATE_INFO {
            cbSize: size_of::<SW_DEVICE_CREATE_INFO>() as u32,
            pszInstanceId: instance_id.as_ptr(),
            pszzHardwareIds: hardware_ids.as_ptr(),
            pszzCompatibleIds: compatible_ids.as_ptr(),
            pContainerId: std::ptr::null(),
            CapabilityFlags: (SWDeviceCapabilitiesRemovable
                | SWDeviceCapabilitiesSilentInstall
                | SWDeviceCapabilitiesDriverRequired) as u32,
            pszDeviceDescription: description.as_ptr(),
            pszDeviceLocation: std::ptr::null(),
            pSecurityDescriptor: std::ptr::null(),
        };
        let mut handle = std::ptr::null_mut();
        let result = unsafe {
            SwDeviceCreate(
                enumerator.as_ptr(),
                parent.as_ptr(),
                &create_info,
                0,
                std::ptr::null(),
                Some(on_device_created),
                callback_context,
                &mut handle,
            )
        };
        if result < 0 {
            // No callback will be delivered for a synchronous failure, so
            // reclaim the context reference here.
            let _ = unsafe { Arc::from_raw(callback_context.cast::<CreateCallbackState>()) };
            return Err(format!(
                "SwDeviceCreate failed with {}",
                format_hresult(result)
            ));
        }

        match receiver.recv_timeout(CREATE_TIMEOUT) {
            Ok(Ok(())) => Ok(handle),
            Ok(Err(callback_result)) => {
                unsafe { SwDeviceClose(handle) };
                Err(format!(
                    "virtual display driver rejected the device: {}",
                    format_hresult(callback_result)
                ))
            }
            Err(error) => {
                unsafe { SwDeviceClose(handle) };
                Err(format!(
                    "timed out waiting for virtual display driver: {error}"
                ))
            }
        }
    }
}

impl Drop for VirtualDisplayManager {
    fn drop(&mut self) {
        self.close();
    }
}
