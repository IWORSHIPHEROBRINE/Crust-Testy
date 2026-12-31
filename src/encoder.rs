//! H.264 or HEVC encoding through Windows, so any brand of graphics card works.

use crate::buffer::{Packet, SECOND};
use crate::mp4::set_video_attributes;
use crate::video::Converter;
use std::mem::ManuallyDrop;
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VARIANT;
use windows::core::{Error, GUID, Interface, Result};

/// H.264 or HEVC encoders on this PC: chips on the graphics card, or Windows' own that runs on the CPU.
pub fn available(chip: bool, hevc: bool) -> Result<Vec<IMFActivate>> {
    // Set this variable to test the CPU encoder on a PC that has a chip.
    if chip && std::env::var_os("CRUST_USE_CPU").is_some() {
        return Ok(Vec::new());
    }
    let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
    let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: if hevc { MFVideoFormat_HEVC } else { MFVideoFormat_H264 } };
    let kind = if chip { MFT_ENUM_FLAG_HARDWARE } else { MFT_ENUM_FLAG_SYNCMFT };
    let (mut found, mut count) = (std::ptr::null_mut(), 0);
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            kind | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            Some(&output),
            &mut found,
            &mut count,
        )?;
        let list = (0..count as usize).filter_map(|i| std::ptr::read(found.add(i))).collect();
        CoTaskMemFree(Some(found as _));
        Ok(list)
    }
}

#[derive(Clone, Copy)]
pub struct Settings {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// For H.264. HEVC looks the same with a third less.
    pub bitrate: u32,
    /// Used if the PC has a chip for it.
    pub hevc: bool,
}

/// D3D11 returns this HRESULT when a nonblocking staging readback is not ready yet.
fn gpu_readback_pending(code: windows::core::HRESULT) -> bool {
    code.0 as u32 == 0x887A000A // DXGI_ERROR_WAS_STILL_DRAWING
}

/// Reserve CPU capacity for the game and capture path instead of oversubscribing small machines.
fn cpu_encoder_workers(logical_processors: usize) -> u32 {
    logical_processors.saturating_sub(2).clamp(1, 4) as u32
}

pub struct Encoder {
    activate: IMFActivate,
    transform: IMFTransform,
    kind: Kind,
    frame_time: i64,
    /// What this encoder really makes.
    pub hevc: bool,
    pub bitrate: u32,
}

enum Kind {
    Chip {
        events: IMFMediaEventGenerator,
        textures: IMFVideoSampleAllocatorEx,
        /// How many frames the encoder has asked for.
        wanted: u32,
    },
    /// For PCs without a chip. Frames are copied from the GPU to memory and encoded on the CPU.
    Cpu(Cpu),
}

struct Cpu {
    context: ID3D11DeviceContext,
    target: ID3D11Texture2D,
    /// The CPU reads one while the GPU fills the other, so neither waits for the other.
    copies: [ID3D11Texture2D; 2],
    times: [Option<i64>; 2],
    turn: usize,
    width: usize,
    height: usize,
    output_size: u32,
    done: Vec<Packet>,
}

#[cfg(test)]
mod worker_tests {
    use super::{cpu_encoder_workers, gpu_readback_pending};
    use windows::core::HRESULT;

    #[test]
    fn only_gpu_still_drawing_is_a_droppable_readback_condition() {
        assert!(gpu_readback_pending(HRESULT(0x887A000A_u32 as i32)));
        assert!(!gpu_readback_pending(HRESULT(0)));
        assert!(!gpu_readback_pending(HRESULT(0x80004005_u32 as i32)));
    }

    #[test]
    fn cpu_encoder_does_not_oversubscribe_small_processors() {
        assert_eq!(cpu_encoder_workers(1), 1);
        assert_eq!(cpu_encoder_workers(2), 1);
        assert_eq!(cpu_encoder_workers(4), 2);
        assert_eq!(cpu_encoder_workers(8), 4);
        assert_eq!(cpu_encoder_workers(32), 4);
    }
}

impl Encoder {
    pub fn new(device: &ID3D11Device, settings: Settings) -> Result<Self> {
        let mut error = Error::new(MF_E_TOPO_CODEC_NOT_FOUND, "No video encoder found");
        // A PC with two graphics cards lists both, and only one fits our device.
        for (chip, hevc) in [(true, true), (true, false), (false, false)] {
            if hevc && !settings.hevc {
                continue;
            }
            for activate in available(chip, hevc)? {
                match Self::open(&activate, chip, device, Settings { hevc, ..settings }) {
                    Ok(e) => {
                        if settings.hevc && !hevc {
                            crate::log("No HEVC encoder chip available. Using H.264.");
                        }
                        if !chip {
                            crate::log("No video encoder chip available. Encoding on the CPU.");
                        }
                        return Ok(e);
                    }
                    Err(e) => {
                        let _ = unsafe { activate.ShutdownObject() };
                        error = e;
                    }
                }
            }
        }
        Err(error)
    }

    fn open(activate: &IMFActivate, chip: bool, device: &ID3D11Device, settings: Settings) -> Result<Self> {
        let Settings { width, height, fps, hevc, .. } = settings;
        let bitrate = if hevc { settings.bitrate / 3 * 2 } else { settings.bitrate };
        unsafe {
            let transform: IMFTransform = activate.ActivateObject()?;
            let (mut token, mut manager) = (0, None);
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.unwrap();
            manager.ResetDevice(device, token)?;
            if chip {
                transform.GetAttributes()?.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
                transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
            }

            // Brands support different settings, so an unsupported one is skipped.
            let codec: ICodecAPI = transform.cast()?;
            let set = |key: &GUID, value: VARIANT| {
                let _ = codec.SetValue(key, &value);
            };
            set(
                &CODECAPI_AVEncCommonRateControlMode,
                (eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32).into(),
            );
            set(&CODECAPI_AVEncCommonMeanBitRate, bitrate.into());
            // With a higher limit, a match uses it all the time after a calm menu.
            set(&CODECAPI_AVEncCommonMaxBitRate, bitrate.into());
            set(&CODECAPI_AVEncMPVGOPSize, fps.into()); // a keyframe every second
            set(&CODECAPI_AVEncMPVDefaultBPictureCount, 0u32.into());
            // On the CPU this mode takes a third more work.
            set(&CODECAPI_AVLowLatencyMode, chip.into());
            if !chip {
                set(&CODECAPI_AVEncCommonQualityVsSpeed, 0u32.into()); // fastest
                // Leave at least two logical processors outside the CPU encoder when possible.
                // This reduces contention with the game and the capture thread on small CPUs.
                set(
                    &CODECAPI_AVEncNumWorkerThreads,
                    cpu_encoder_workers(std::thread::available_parallelism().map_or(2, |n| n.get())).into(),
                );
            }

            let output = MFCreateMediaType()?;
            set_video_attributes(&output, width, height, fps)?;
            output.SetGUID(&MF_MT_SUBTYPE, if hevc { &MFVideoFormat_HEVC } else { &MFVideoFormat_H264 })?;
            output.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            let profile = if hevc { eAVEncH265VProfile_Main_420_8.0 } else { eAVEncH264VProfile_High.0 };
            output.SetUINT32(&MF_MT_MPEG2_PROFILE, profile as u32)?;
            transform.SetOutputType(0, &output, 0)?;
            let nv12 = MFCreateMediaType()?;
            set_video_attributes(&nv12, width, height, fps)?;
            nv12.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            transform.SetInputType(0, &nv12, 0)?;

            let kind = if chip {
                // Hands out textures the encoder has finished with, so none is overwritten in use.
                let mut raw = std::ptr::null_mut();
                MFCreateVideoSampleAllocatorEx(&IMFVideoSampleAllocatorEx::IID, &mut raw)?;
                let textures = IMFVideoSampleAllocatorEx::from_raw(raw);
                textures.SetDirectXManager(&manager)?;
                let mut attributes = None;
                MFCreateAttributes(&mut attributes, 1)?;
                let attributes = attributes.unwrap();
                attributes.SetUINT32(&MF_SA_D3D11_BINDFLAGS, D3D11_BIND_RENDER_TARGET.0 as u32)?;
                // Bound in-flight hardware frames. A large pool adds latency and keeps several
                // full-resolution surfaces resident without improving a saturated encoder.
                textures.InitializeSampleAllocatorEx(2, 4, &attributes, &nv12)?;
                Kind::Chip { events: transform.cast()?, textures, wanted: 0 }
            } else {
                // Encoding takes real CPU time here, so this thread must not outrank the game.
                Kind::Cpu(Cpu::new(device, &transform, width, height)?)
            };

            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(Encoder { activate: activate.clone(), transform, kind, frame_time: SECOND / fps as i64, hevc, bitrate })
        }
    }

    /// Hands over every finished frame, without waiting for more.
    #[allow(non_upper_case_globals)] // Windows' own names
    pub fn poll(&mut self, mut out: impl FnMut(Packet)) -> Result<()> {
        let (events, wanted) = match &mut self.kind {
            Kind::Chip { events, wanted, .. } => (events, wanted),
            Kind::Cpu(cpu) => {
                cpu.done.drain(..).for_each(out);
                return Ok(());
            }
        };
        loop {
            let event = match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(e) => e,
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(()),
                Err(e) => return Err(e),
            };
            unsafe {
                event.GetStatus()?.ok()?;
                match MF_EVENT_TYPE(event.GetType()? as i32) {
                    METransformNeedInput => *wanted += 1,
                    METransformHaveOutput => {
                        if let Some(p) = take_output(&self.transform, None)? {
                            out(p);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    /// False when the encoder was too busy and the frame was dropped.
    pub fn encode(&mut self, converter: &Converter, pts: i64) -> Result<bool> {
        let (textures, wanted) = match &mut self.kind {
            Kind::Chip { textures, wanted, .. } => (textures, wanted),
            Kind::Cpu(cpu) => return cpu.encode(&self.transform, converter, pts, self.frame_time),
        };
        // The GPU is swamped: drop this frame, never slow the game down by waiting.
        if *wanted == 0 {
            return Ok(false);
        }
        unsafe {
            let sample = match textures.AllocateSample() {
                Ok(s) => s,
                Err(e) if e.code() == MF_E_SAMPLEALLOCATOR_EMPTY => return Ok(false),
                Err(e) => return Err(e),
            };
            let buffer: IMFDXGIBuffer = sample.GetBufferByIndex(0)?.cast()?;
            let mut raw = std::ptr::null_mut();
            buffer.GetResource(&ID3D11Texture2D::IID, &mut raw)?;
            let texture = ID3D11Texture2D::from_raw(raw);
            converter.convert(&texture, buffer.GetSubresourceIndex()?)?;
            sample.SetSampleTime(pts)?;
            sample.SetSampleDuration(self.frame_time)?;
            self.transform.ProcessInput(0, &sample, 0)?;
        }
        *wanted -= 1;
        Ok(true)
    }
}

impl Cpu {
    fn new(device: &ID3D11Device, transform: &IMFTransform, width: u32, height: u32) -> Result<Self> {
        let texture = |usage, bind: i32, access: i32| -> Result<ID3D11Texture2D> {
            let mut t = None;
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: usage,
                BindFlags: bind as u32,
                CPUAccessFlags: access as u32,
                ..Default::default()
            };
            unsafe { device.CreateTexture2D(&desc, None, Some(&mut t))? };
            Ok(t.unwrap())
        };
        let copy = || texture(D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ.0);
        Ok(Cpu {
            context: unsafe { device.GetImmediateContext()? },
            target: texture(D3D11_USAGE_DEFAULT, D3D11_BIND_RENDER_TARGET.0, 0)?,
            copies: [copy()?, copy()?],
            times: [None; 2],
            turn: 0,
            width: width as usize,
            height: height as usize,
            output_size: unsafe { transform.GetOutputStreamInfo(0)? }.cbSize.max(width * height * 3 / 2),
            // Reuse a small output batch without repeated growth on the CPU fallback.
            done: Vec::with_capacity(4),
        })
    }

    fn encode(&mut self, transform: &IMFTransform, converter: &Converter, pts: i64, duration: i64) -> Result<bool> {
        // Drain first: a slow software encoder may still have output waiting. Feeding it
        // before collecting that output can return MF_E_NOTACCEPTING and stop capture.
        while let Some(p) = take_output(transform, Some(self.output_size))? {
            self.done.push(p);
        }
        converter.convert(&self.target, 0)?;
        unsafe { self.context.CopyResource(&self.copies[self.turn], &self.target) };
        self.times[self.turn] = Some(pts);
        self.turn ^= 1;
        let Some(pts) = self.times[self.turn].take() else { return Ok(true) };
        unsafe {
            // A staging texture may still be busy. Avoid allocating a COM sample
            // for frames that the nonblocking readback path will drop.
            let Some(buffer) = self.read(&self.copies[self.turn])? else { return Ok(false) };
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(pts)?;
            sample.SetSampleDuration(duration)?;
            match transform.ProcessInput(0, &sample, 0) {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_NOTACCEPTING => return Ok(false),
                Err(e) => return Err(e),
            }
        }
        while let Some(p) = take_output(transform, Some(self.output_size))? {
            self.done.push(p);
        }
        Ok(true)
    }

    /// Copies a picture into memory without the padding the GPU adds to each row.
    fn read(&self, copy: &ID3D11Texture2D) -> Result<Option<IMFMediaBuffer>> {
        // NV12: full height of brightness rows, then half as many colour rows.
        let rows = self.height * 3 / 2;
        let size = self.width * rows;
        unsafe {
            let mut from = D3D11_MAPPED_SUBRESOURCE::default();
            // Never block the capture thread waiting for the GPU copy. A late staging
            // texture costs one frame, not a hitch in the game.
            if let Err(e) = self.context.Map(copy, 0, D3D11_MAP_READ, 0x100000, Some(&mut from)) {
                if gpu_readback_pending(e.code()) {
                    return Ok(None); // DXGI_ERROR_WAS_STILL_DRAWING
                }
                return Err(e);
            }
            // Allocate the CPU-side sample only after the GPU readback is ready.
            let buffer = match MFCreateMemoryBuffer(size as u32) {
                Ok(buffer) => buffer,
                Err(e) => {
                    self.context.Unmap(copy, 0);
                    return Err(e);
                }
            };
            let mut to = std::ptr::null_mut();
            if let Err(e) = buffer.Lock(&mut to, None, None) {
                self.context.Unmap(copy, 0);
                return Err(e);
            }
            if from.RowPitch as usize == self.width {
                // Common low-resolution widths are naturally aligned; one copy avoids
                // per-row pointer arithmetic and calls on the CPU fallback path.
                std::ptr::copy_nonoverlapping(from.pData as *const u8, to, size);
            } else {
                for row in 0..rows {
                    let source = (from.pData as *const u8).add(row * from.RowPitch as usize);
                    std::ptr::copy_nonoverlapping(source, to.add(row * self.width), self.width);
                }
            }
            let unlock = buffer.Unlock();
            self.context.Unmap(copy, 0);
            unlock?;
            buffer.SetCurrentLength(size as u32)?;
            Ok(Some(buffer))
        }
    }
}

/// Takes one encoded frame, if ready. The CPU encoder wants a buffer of `size` to write into.
fn take_output(transform: &IMFTransform, size: Option<u32>) -> Result<Option<Packet>> {
    unsafe {
        let mut output = [MFT_OUTPUT_DATA_BUFFER::default()];
        if let Some(size) = size {
            let sample = MFCreateSample()?;
            sample.AddBuffer(&MFCreateMemoryBuffer(size)?)?;
            output[0].pSample = ManuallyDrop::new(Some(sample));
        }
        let mut status = 0;
        let result = transform.ProcessOutput(0, &mut output, &mut status);
        let sample = ManuallyDrop::take(&mut output[0].pSample);
        ManuallyDrop::drop(&mut output[0].pEvents);
        match result {
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                transform.SetOutputType(0, &transform.GetOutputAvailableType(0, 0)?, 0)?;
                return Ok(None);
            }
            other => other?,
        }
        let Some(sample) = sample else { return Ok(None) };
        // Read sample metadata before locking the buffer. Any fallible COM call while
        // locked would otherwise return early and leave the Media Foundation buffer locked.
        let pts = sample.GetSampleTime()?;
        let key = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
        let buffer = sample.ConvertToContiguousBuffer()?;
        let (mut data, mut length) = (std::ptr::null_mut(), 0);
        buffer.Lock(&mut data, None, Some(&mut length))?;
        if length == 0 {
            buffer.Unlock()?;
            return Ok(None);
        }
        let bytes: Arc<[u8]> = std::slice::from_raw_parts(data, length as usize).into();
        buffer.Unlock()?;
        Ok(Some(Packet { pts, key, data: bytes }))
    }
}

impl Encoder {
    /// Lets a chip finish the frames it is working on. It does that on its own threads, and closing it
    /// under them crashes the app.
    #[allow(non_upper_case_globals)] // Windows' own names
    fn finish(&self) -> Result<()> {
        let Kind::Chip { events, .. } = &self.kind else { return Ok(()) };
        // A broken graphics driver may never answer.
        let deadline = Instant::now() + Duration::from_secs(2);
        unsafe {
            self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)?;
            while Instant::now() < deadline {
                match events.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                    Ok(event) => match MF_EVENT_TYPE(event.GetType()? as i32) {
                        METransformDrainComplete => return Ok(()),
                        METransformHaveOutput => drop(take_output(&self.transform, None)?),
                        _ => {}
                    },
                    Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => std::thread::sleep(Duration::from_millis(1)),
                    Err(e) => return Err(e),
                }
            }
        }
        crate::log("The video encoder did not finish in time.");
        Ok(())
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.finish();
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            let _ = self.activate.ShutdownObject();
        }
    }
}
