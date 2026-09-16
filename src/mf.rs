use log::{info, warn};
use std::ptr;
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, MF_VERSION, MFMediaType_Video, MFSTARTUP_LITE, MFShutdown, MFStartup,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_LOCALMFT,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_ENUM_FLAG_TRANSCODE_ONLY,
    MFT_FRIENDLY_NAME_Attribute, MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoFormat_H264,
    MFVideoFormat_NV12,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::core::PWSTR;

pub fn probe_hardware_h264() {
    if let Err(error) = unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) } {
        warn!("Media Foundation startup failed: {error}");
        return;
    }

    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    let flags = MFT_ENUM_FLAG_HARDWARE
        | MFT_ENUM_FLAG_SYNCMFT
        | MFT_ENUM_FLAG_LOCALMFT
        | MFT_ENUM_FLAG_SORTANDFILTER
        | MFT_ENUM_FLAG_TRANSCODE_ONLY;
    let mut activates: *mut Option<IMFActivate> = ptr::null_mut();
    let mut count = 0u32;
    let result = unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags,
            Some(&input),
            Some(&output),
            &mut activates,
            &mut count,
        )
    };

    if let Err(error) = result {
        warn!("Media Foundation H.264 hardware encoder enumeration failed: {error}");
    } else if count == 0 {
        warn!("Media Foundation reported no H.264 hardware encoder for NV12 input");
    } else {
        for index in 0..count as usize {
            let Some(activate) =
                (unsafe { activates.add(index).as_ref() }).and_then(|entry| entry.as_ref())
            else {
                continue;
            };
            let mut name = PWSTR::null();
            let mut name_len = 0u32;
            let friendly_name = unsafe {
                activate.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut name, &mut name_len)
            }
            .ok()
            .map(|_| {
                let value = unsafe { name.as_wide() }
                    .get(..name_len as usize)
                    .unwrap_or_default();
                let text = String::from_utf16_lossy(value);
                unsafe {
                    CoTaskMemFree(Some(name.0 as _));
                }
                text
            })
            .unwrap_or_else(|| "<unnamed MFT>".to_owned());
            info!("Media Foundation H.264 hardware encoder: {friendly_name}");
        }
    }

    if !activates.is_null() {
        unsafe {
            CoTaskMemFree(Some(activates as _));
        }
    }
    let _ = unsafe { MFShutdown() };
}
