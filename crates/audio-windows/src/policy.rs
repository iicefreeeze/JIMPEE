//! Windows 10/11 per-process audio endpoint routing via AudioPolicyConfigFactory.
//!
//! Dynamically resolves `RoGetActivationFactory` from `combase.dll` so it links cleanly
//! on both MSVC and GNU toolchains and degrades gracefully across Windows 10/11 builds.

#[cfg(windows)]
use crate::com::ComGuard;
#[cfg(windows)]
use windows::{
    core::{s, w, GUID, HRESULT, HSTRING},
    Win32::Media::Audio::{eConsole, eRender, EDataFlow, ERole},
    Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW},
};

#[cfg(windows)]
const IID_IAUDIO_POLICY_CONFIG_FACTORY_V2: GUID =
    GUID::from_u128(0xab3d4648_e242_459f_b02f_541c70306324);
#[cfg(windows)]
const IID_IAUDIO_POLICY_CONFIG_FACTORY_V1: GUID =
    GUID::from_u128(0x2a59116d_6c4f_45e0_a74f_707e3fef9258);

/// Attempts to persistently route a process (`pid`) to a specific Windows audio endpoint ID.
pub fn set_process_audio_endpoint(pid: u32, endpoint_id: &str) -> Result<bool, String> {
    #[cfg(not(windows))]
    {
        let _ = (pid, endpoint_id);
        Ok(false)
    }

    #[cfg(windows)]
    {
        if pid == 0 || endpoint_id.is_empty() {
            return Ok(false);
        }
        let _com = ComGuard::init_mta();

        unsafe {
            let Ok(combase) = LoadLibraryW(w!("combase.dll")) else {
                return Ok(false);
            };
            let Some(proc_addr) = GetProcAddress(combase, s!("RoGetActivationFactory")) else {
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

                if hr.is_ok() && !factory_ptr.is_null() {
                    let dev_str = format!(
                        "\\\\?\\SWD#MMDEVAPI#{endpoint_id}#{{e6327cad-dcec-4949-ae8a-991e976a79d2}}"
                    );
                    let hdev = HSTRING::from(dev_str);

                    type SetPersistedFn = unsafe extern "system" fn(
                        this: *mut std::ffi::c_void,
                        process_id: u32,
                        flow: EDataFlow,
                        role: ERole,
                        device_id: *mut std::ffi::c_void,
                    ) -> HRESULT;

                    type ReleaseFn = unsafe extern "system" fn(this: *mut std::ffi::c_void) -> u32;

                    let vtable = *(factory_ptr as *const *const *const std::ffi::c_void);
                    let set_fn: SetPersistedFn = std::mem::transmute(*vtable.add(25));
                    let call_hr = set_fn(
                        factory_ptr,
                        pid,
                        eRender,
                        eConsole,
                        std::mem::transmute_copy(&hdev),
                    );

                    // Release COM reference (IUnknown::Release is vtable index 2)
                    let release_fn: ReleaseFn = std::mem::transmute(*vtable.add(2));
                    let _ = release_fn(factory_ptr);

                    if call_hr.is_ok() {
                        log::info!(
                            "Routed PID {pid} to endpoint {endpoint_id} via AudioPolicyConfig"
                        );
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    }
}

#[cfg(windows)]
const CLSID_POLICY_CONFIG_CLIENT: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);
#[cfg(windows)]
const IID_IPOLICY_CONFIG: GUID = GUID::from_u128(0xf8679f50_850a_41cf_9c72_430f290290c8);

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
        use windows::{
            core::PCWSTR,
            Win32::Media::Audio::{eCommunications, eMultimedia},
            Win32::System::Com::{CoCreateInstance, CLSCTX_ALL},
        };

        let _com = ComGuard::init_mta();
        let wide: Vec<u16> = endpoint_id.encode_utf16().chain(std::iter::once(0)).collect();

        unsafe {
            let mut ptr: *mut std::ffi::c_void = std::ptr::null_mut();
            let hr = CoCreateInstance::<_, windows::core::IUnknown>(
                &CLSID_POLICY_CONFIG_CLIENT,
                None,
                CLSCTX_ALL,
            )
            .and_then(|unk| {
                let hr = (windows::core::Interface::vtable(&unk).QueryInterface)(
                    windows::core::Interface::as_raw(&unk),
                    &IID_IPOLICY_CONFIG,
                    &mut ptr,
                );
                if hr.is_ok() {
                    Ok(())
                } else {
                    Err(windows::core::Error::from_hresult(hr))
                }
            });

            if hr.is_err() || ptr.is_null() {
                log::warn!("IPolicyConfig unavailable: {hr:?}");
                return Ok(false);
            }

            type SetDefaultEndpointFn = unsafe extern "system" fn(
                this: *mut std::ffi::c_void,
                device_id: PCWSTR,
                role: ERole,
            ) -> HRESULT;
            type ReleaseFn = unsafe extern "system" fn(this: *mut std::ffi::c_void) -> u32;

            let vtable = *(ptr as *const *const *const std::ffi::c_void);
            let set_fn: SetDefaultEndpointFn = std::mem::transmute(*vtable.add(13));

            let mut any_ok = false;
            for role in [eConsole, eMultimedia, eCommunications] {
                let call_hr = set_fn(ptr, PCWSTR(wide.as_ptr()), role);
                if call_hr.is_ok() {
                    any_ok = true;
                }
            }

            let release_fn: ReleaseFn = std::mem::transmute(*vtable.add(2));
            let _ = release_fn(ptr);

            if any_ok {
                log::info!("Switched Windows default audio endpoint to {endpoint_id}");
            }
            Ok(any_ok)
        }
    }
}
