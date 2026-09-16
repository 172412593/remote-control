use std::sync::{Arc, Mutex};

use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT,
    D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_OPTIMAL_SPEED, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
    ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL,
};
use windows_capture::d3d11::SendDirectX;
use windows_core::Interface;

pub type SharedDeviceContext = Arc<Mutex<SendDirectX<ID3D11DeviceContext>>>;

pub struct GpuNv12Converter {
    context: SharedDeviceContext,
    source_width: u32,
    source_height: u32,
    output_width: u32,
    output_height: u32,
    video_device: ID3D11VideoDevice,
    processor_enum: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    slots: Vec<GpuSlot>,
    next_slot: usize,
}

struct GpuSlot {
    output_texture: ID3D11Texture2D,
    output_view: ID3D11VideoProcessorOutputView,
}

impl GpuNv12Converter {
    pub fn new(
        device: ID3D11Device,
        context: SharedDeviceContext,
        source_width: u32,
        source_height: u32,
        output_width: u32,
        output_height: u32,
        fps: u32,
    ) -> windows::core::Result<Self> {
        let video_device = device.cast::<ID3D11VideoDevice>()?;
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: fps.max(1),
                Denominator: 1,
            },
            InputWidth: source_width,
            InputHeight: source_height,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: fps.max(1),
                Denominator: 1,
            },
            OutputWidth: output_width,
            OutputHeight: output_height,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        let processor_enum = unsafe { video_device.CreateVideoProcessorEnumerator(&content)? };
        let input_flags =
            unsafe { processor_enum.CheckVideoProcessorFormat(DXGI_FORMAT_B8G8R8A8_UNORM)? };
        let output_flags = unsafe { processor_enum.CheckVideoProcessorFormat(DXGI_FORMAT_NV12)? };
        if input_flags & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0 as u32 == 0
            || output_flags & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0 as u32 == 0
        {
            return Err(windows::core::Error::new(
                windows::core::HRESULT(0x80004005u32 as i32),
                "D3D11 video processor does not support BGRA input and NV12 output",
            ));
        }
        let processor = unsafe { video_device.CreateVideoProcessor(&processor_enum, 0)? };

        let output_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        // Keep a small texture ring. The asynchronous encoder may still be
        // reading the previous DXGI surface when the next frame arrives;
        // rotating three surfaces bounds in-flight work without introducing a
        // CPU readback or an unbounded queue.
        let mut slots = Vec::with_capacity(3);
        for _ in 0..3 {
            let output_texture = create_texture(
                &device,
                output_width,
                output_height,
                DXGI_FORMAT_NV12,
                (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            )?;
            let mut output_view = None;
            unsafe {
                video_device.CreateVideoProcessorOutputView(
                    &output_texture,
                    &processor_enum,
                    &output_desc,
                    Some(&mut output_view),
                )?;
            }
            slots.push(GpuSlot {
                output_texture,
                output_view: output_view.ok_or_else(|| {
                    windows::core::Error::from(windows::Win32::Foundation::E_POINTER)
                })?,
            });
        }
        Ok(Self {
            context,
            source_width,
            source_height,
            output_width,
            output_height,
            video_device,
            processor_enum,
            processor,
            slots,
            next_slot: 0,
        })
    }

    pub fn convert(
        &mut self,
        source: &ID3D11Texture2D,
    ) -> windows::core::Result<SendDirectX<ID3D11Texture2D>> {
        let context = self.context.lock().map_err(|_| {
            windows::core::Error::new(
                windows::core::HRESULT(0x80004005u32 as i32),
                "D3D11 context mutex poisoned",
            )
        })?;
        let slot = &self.slots[self.next_slot];
        let input_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut input_view = None;
        unsafe {
            self.video_device.CreateVideoProcessorInputView(
                source,
                &self.processor_enum,
                &input_desc,
                Some(&mut input_view),
            )?;
        }
        let input_view = input_view
            .ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_POINTER))?;
        unsafe {
            let stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                OutputIndex: 0,
                InputFrameOrField: 0,
                PastFrames: 0,
                FutureFrames: 0,
                ppPastSurfaces: std::ptr::null_mut(),
                pInputSurface: std::mem::ManuallyDrop::new(Some(input_view)),
                ppFutureSurfaces: std::ptr::null_mut(),
                ppPastSurfacesRight: std::ptr::null_mut(),
                pInputSurfaceRight: std::mem::ManuallyDrop::new(None),
                ppFutureSurfacesRight: std::ptr::null_mut(),
            };
            let video_context = context.0.cast::<ID3D11VideoContext>()?;
            video_context.VideoProcessorBlt(&self.processor, &slot.output_view, 0, &[stream])?;
            context.0.Flush();
        }
        let output = SendDirectX::new(slot.output_texture.clone());
        self.next_slot = (self.next_slot + 1) % self.slots.len();
        Ok(output)
    }

    pub const fn source_size(&self) -> (u32, u32) {
        (self.source_width, self.source_height)
    }
    pub const fn output_size(&self) -> (u32, u32) {
        (self.output_width, self.output_height)
    }
}

fn create_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    bind_flags: u32,
) -> windows::core::Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width.max(2),
        Height: height.max(2),
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind_flags,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut texture = None;
    unsafe {
        device.CreateTexture2D(&desc, None, Some(&mut texture))?;
    }
    texture.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_POINTER))
}
