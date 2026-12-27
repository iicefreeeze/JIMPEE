//! Windows 10/11 per-process audio endpoint routing via AudioPolicyConfigFactory
//! and default endpoint switching via IPolicyConfig / IPolicyConfigVista.
//!
//! Dynamically resolves `RoGetActivationFactory` from `System32\combase.dll` so it links cleanly
//! on both MSVC and GNU toolchains and degrades gracefully across Windows 10/11 builds.

#[cfg(windows)]
use crate::com::{ComGuard, RoGuard, SystemModuleGuard};
#[cfg(windows)]
use windows::{
    core::{s, w, GUID, HRESULT, HSTRING, PCWSTR},
    Win32::Media::Audio::{eCommunications, eConsole, eMultimedia, eRender, EDataFlow, ERole},
    Win32::System::Com::{CoCreateInstance, CLSCTX_ALL},
    Win32::System::LibraryLoader::GetProcAddress,
};

#[cfg(windows)]
const IID_IAUDIO_POLICY_CONFIG_FACTORY_V2: GUID =
    GUID::from_u128(0xab3d4648_e242_459f_b02f_541c70306324);
#[cfg(windows)]
const IID_IAUDIO_POLICY_CONFIG_FACTORY_V1: GUID =
    GUID::from_u128(0x2a59116d_6c4f_45e0_a74f_707e3fef9258);

#[cfg(windows)]
const CLSID_POLICY_CONFIG_CLIENT: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);
#[cfg(windows)]
const IID_IPOLICY_CONFIG: GUID = GUID::from_u128(0xf8679f50_850a_41cf_9c72_430f290290c8);

#[cfg(windows)]
const CLSID_POLICY_CONFIG_VISTA_CLIENT: GUID =
    GUID::from_u128(0x294935ce_f637_4e7c_a41b_ab255460b862);
#[cfg(windows)]
const IID_IPOLICY_CONFIG_VISTA: GUID = GUID::from_u128(0x568b9108_44bf_40b4_9006_86afe5b5a620);

/// Safely resolves a non-null vtable slot on a raw COM interface pointer.
#[cfg(windows)]
unsafe fn vtable_slot(ptr: *mut std::ffi::c_void, index: usize) -> Option<*const std::ffi::c_void> {
    if ptr.is_null() {
        return None;
    }
    let vtable = *(ptr as *const *const *const std::ffi::c_void);
    if vtable.is_null() {
        return None;
    }
    let slot = *vtable.add(index);
    if slot.is_null() {
        return None;
    }
    Some(slot)
}

/// RAII wrapper for raw undocumented COM interface pointers ensuring `IUnknown::Release` on drop.
#[cfg(windows)]
struct RawComGuard(*mut std::ffi::c_void);

#[cfg(windows)]
impl RawComGuard {
    fn as_ptr(&self) -> *mut std::ffi::c_void {
        self.0
    }
}

#[cfg(windows)]
impl Drop for RawComGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                if let Some(slot) = vtable_slot(self.0, 2) {
                    type ReleaseFn = unsafe extern "system" fn(this: *mut std::ffi::c_void) -> u32;
                    let release_fn: ReleaseFn = std::mem::transmute(slot);
                    let _ = release_fn(self.0);
                }
            }
            self.0 = std::ptr::null_mut();
        }
    }
}

/// Formats an MMDevice endpoint ID into the SWD render interface string expected by
/// `IAudioPolicyConfigFactory::SetPersistedDefaultAudioEndpoint`, preserving strings that are
/// already fully qualified (`\\?\...`).
pub(crate) fn format_render_swd_device_id(endpoint_id: &str) -> String {
    if endpoint_id.starts_with(r"\\?\") {
        endpoint_id.to_string()
    } else {
        format!(r"\\?\SWD#MMDEVAPI#{endpoint_id}#{{e6327cad-dcec-4949-ae8a-991e976a79d2}}")
    }
}

/// Attempts to persistently route a process (`pid`) to a specific Windows audio endpoint ID
/// across Console, Multimedia, and Communications roles.
pub fn set_process_audio_endpoint(pid: u32, endpoint_id: &str) -> Result<bool, String> {
    if endpoint_id.is_empty() {
        return Ok(false);
    }
    persist_process_endpoint(pid, Some(endpoint_id))
}

/// Removes the per-app output of a process so it follows the Windows default device again.
pub fn clear_process_audio_endpoint(pid: u32) -> Result<bool, String> {
    persist_process_endpoint(pid, None)
}

fn persist_process_endpoint(pid: u32, endpoint_id: Option<&str>) -> Result<bool, String> {
    #[cfg(not(windows))]
    {
        let _ = (pid, endpoint_id);
        Ok(false)
    }

    #[cfg(windows)]
    {
        if pid == 0 {
            return Ok(false);
        }
        let _ro = RoGuard::init_mta();
        let _com = ComGuard::init_mta();

        let Some(combase) = SystemModuleGuard::load(w!("combase.dll")) else {
            log::warn!("Failed to load System32\\combase.dll for AudioPolicyConfig");
            return Ok(false);
        };

        unsafe {
            let Some(proc_addr) = GetProcAddress(combase.raw(), s!("RoGetActivationFactory"))
            else {
                log::warn!("RoGetActivationFactory not exported by combase.dll");
                return Ok(false);
            };

            type RoGetActivationFactoryFn = unsafe extern "system" fn(
                activatable_class_id: *mut std::ffi::c_void,
                iid: *const GUID,
                factory: *mut *mut std::ffi::c_void,
            ) -> HRESULT;

            let ro_get_factory: RoGetActivationFactoryFn = std::mem::transmute(proc_addr);
            let class_name = HSTRING::from("Windows.Media.Internal.AudioPolicyConfig");

            for iid in [
                IID_IAUDIO_POLICY_CONFIG_FACTORY_V2,
                IID_IAUDIO_POLICY_CONFIG_FACTORY_V1,
            ] {
                let mut factory_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
                let hr = ro_get_factory(
                    std::mem::transmute_copy(&class_name),
                    &iid,
                    &mut factory_ptr,
                );

                if hr.is_err() || factory_ptr.is_null() {
                    log::debug!(
                        "RoGetActivationFactory(AudioPolicyConfig, {iid:?}) failed: 0x{:08X}",
                        hr.0 as u32
                    );
                    continue;
                }

                let factory = RawComGuard(factory_ptr);
                let Some(set_slot) = vtable_slot(factory.as_ptr(), 25) else {
                    log::warn!("AudioPolicyConfig vtable slot 25 is null");
                    continue;
                };

                type SetPersistedFn = unsafe extern "system" fn(
                    this: *mut std::ffi::c_void,
                    process_id: u32,
                    flow: EDataFlow,
                    role: ERole,
                    device_id: *mut std::ffi::c_void,
                ) -> HRESULT;

                let set_fn: SetPersistedFn = std::mem::transmute(set_slot);
                // An empty HSTRING is a null handle, which Windows reads as "use the default device".
                let hdev = endpoint_id
                    .map(|id| HSTRING::from(format_render_swd_device_id(id)))
                    .unwrap_or_default();

                let mut any_ok = false;
                for role in [eConsole, eMultimedia, eCommunications] {
                    let call_hr = set_fn(
                        factory.as_ptr(),
                        pid,
                        eRender,
                        role,
                        std::mem::transmute_copy(&hdev),
                    );
                    if call_hr.is_ok() {
                        any_ok = true;
                    } else {
                        log::warn!(
                            "SetPersistedDefaultAudioEndpoint failed for PID {pid} role {:?}: 0x{:08X}",
                            role,
                            call_hr.0 as u32
                        );
                    }
                }

                if any_ok {
                    log::info!(
                        "Routed PID {pid} to {} via AudioPolicyConfig (all roles)",
                        endpoint_id.unwrap_or("the Windows default output")
                    );
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

/// Switches the Windows default playback/recording endpoint for Console, Multimedia, and Communications roles.
pub fn set_default_audio_endpoint(endpoint_id: &str) -> Result<bool, String> {
    #[cfg(not(windows))]
    {
        let _ = endpoint_id;
        Ok(false)
    }

    #[cfg(windows)]
    {
        if endpoint_id.is_empty() {
            return Ok(false);
        }

        let _com = ComGuard::init_mta();
        let wide: Vec<u16> = endpoint_id
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        // Try modern IPolicyConfig (slot 13) first, then fall back to IPolicyConfigVista (slot 12).
        let candidates = [
            (CLSID_POLICY_CONFIG_CLIENT, IID_IPOLICY_CONFIG, 13usize),
            (
                CLSID_POLICY_CONFIG_VISTA_CLIENT,
                IID_IPOLICY_CONFIG_VISTA,
                12usize,
            ),
        ];

        unsafe {
            let mut acquired: Option<(RawComGuard, usize)> = None;
            for (clsid, iid, slot_idx) in candidates {
                let mut ptr: *mut std::ffi::c_void = std::ptr::null_mut();
                let res = CoCreateInstance::<_, windows::core::IUnknown>(&clsid, None, CLSCTX_ALL)
                    .and_then(|unk| {
                        let hr = (windows::core::Interface::vtable(&unk).QueryInterface)(
                            windows::core::Interface::as_raw(&unk),
                            &iid,
                            &mut ptr,
                        );
                        if hr.is_ok() && !ptr.is_null() {
                            Ok(())
                        } else {
                            Err(windows::core::Error::from_hresult(hr))
                        }
                    });

                match res {
                    Ok(()) => {
                        acquired = Some((RawComGuard(ptr), slot_idx));
                        break;
                    }
                    Err(e) => {
                        log::debug!("PolicyConfig candidate {iid:?} unavailable: {e}");
                    }
                }
            }

            let Some((policy, slot_idx)) = acquired else {
                log::warn!("Neither IPolicyConfig nor IPolicyConfigVista is available");
                return Ok(false);
            };

            let Some(set_slot) = vtable_slot(policy.as_ptr(), slot_idx) else {
                log::warn!("IPolicyConfig vtable slot {slot_idx} is null");
                return Ok(false);
            };

            type SetDefaultEndpointFn = unsafe extern "system" fn(
                this: *mut std::ffi::c_void,
                device_id: PCWSTR,
                role: ERole,
            ) -> HRESULT;

            let set_fn: SetDefaultEndpointFn = std::mem::transmute(set_slot);

            let mut any_ok = false;
            let mut last_err: Option<HRESULT> = None;
            for role in [eConsole, eMultimedia, eCommunications] {
                let call_hr = set_fn(policy.as_ptr(), PCWSTR(wide.as_ptr()), role);
                if call_hr.is_ok() {
                    any_ok = true;
                } else {
                    last_err = Some(call_hr);
                    log::warn!(
                        "SetDefaultEndpoint({endpoint_id}, role={role:?}) failed: 0x{:08X}",
                        call_hr.0 as u32
                    );
                }
            }

            if any_ok {
                log::info!("Switched Windows default audio endpoint to {endpoint_id}");
                Ok(true)
            } else if let Some(hr) = last_err {
                Err(format!(
                    "SetDefaultEndpoint failed for {endpoint_id}: HRESULT 0x{:08X}",
                    hr.0 as u32
                ))
            } else {
                Ok(false)
            }
        }
    }
}
