use std::ffi::c_void;

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HMODULE, WAIT_ABANDONED, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
use windows::Win32::System::Memory::{
    FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile,
};
use windows::Win32::System::Threading::{OpenMutexW, ReleaseMutex, SYNCHRONIZATION_SYNCHRONIZE, WaitForSingleObject};
use windows::core::{HSTRING, Interface};

const NAME_LEN: usize = 256;
const MAX_SENDERS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SenderInfo {
    pub share_handle: u32,
    pub width: u32,
    pub height: u32,
    pub format: u32,
}

struct MappedView {
    handle: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
}

impl MappedView {
    fn open(name: &str) -> Option<Self> {
        unsafe {
            let handle = OpenFileMappingW(FILE_MAP_READ.0, false, &HSTRING::from(name)).ok()?;
            let view = MapViewOfFile(handle, FILE_MAP_READ, 0, 0, 0);
            if view.Value.is_null() {
                let _ = CloseHandle(handle);
                return None;
            }
            Some(Self { handle, view })
        }
    }

    fn bytes(&self, len: usize) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.view.Value as *const u8, len) }
    }
}

impl Drop for MappedView {
    fn drop(&mut self) {
        unsafe {
            let _ = UnmapViewOfFile(self.view);
            let _ = CloseHandle(self.handle);
        }
    }
}

fn c_str(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

pub fn list_senders() -> Vec<String> {
    let Some(map) = MappedView::open("SpoutSenderNames") else {
        return Vec::new();
    };
    let data = map.bytes(NAME_LEN * MAX_SENDERS);
    data.chunks(NAME_LEN)
        .map(c_str)
        .take_while(|s| !s.is_empty())
        .collect()
}

pub fn sender_info(name: &str) -> Option<SenderInfo> {
    let map = MappedView::open(name)?;
    let b = map.bytes(20);
    let u = |i: usize| u32::from_le_bytes(b[i * 4..i * 4 + 4].try_into().unwrap());
    Some(SenderInfo {
        share_handle: u(0),
        width: u(1),
        height: u(2),
        format: u(3),
    })
}

pub fn ffmpeg_pix_fmt(format: u32) -> Result<(&'static str, u32)> {
    Ok(match DXGI_FORMAT(format as i32) {
        DXGI_FORMAT_UNKNOWN | DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB => ("bgra", 4),
        DXGI_FORMAT_B8G8R8X8_UNORM | DXGI_FORMAT_B8G8R8X8_UNORM_SRGB => ("bgr0", 4),
        DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB => ("rgba", 4),
        DXGI_FORMAT_R10G10B10A2_UNORM => ("x2bgr10le", 4),
        DXGI_FORMAT_R16G16B16A16_FLOAT => ("rgbaf16le", 8),
        other => bail!("unsupported Spout texture format {}", other.0),
    })
}

pub struct Receiver {
    pub name: String,
    pub info: SenderInfo,
    pub adapter_luid: (u32, i32),
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    shared: ID3D11Texture2D,
    staging: Vec<ID3D11Texture2D>,
    next: usize,
    filled: usize,
    mutex: Option<HANDLE>,
    bytes_per_pixel: u32,
}

impl Receiver {
    pub fn open(name: &str) -> Result<Self> {
        let info = sender_info(name).ok_or_else(|| anyhow!("Spout sender '{name}' not found"))?;
        let (_, bytes_per_pixel) = ffmpeg_pix_fmt(info.format)?;
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
        let mut last_err = anyhow!("no GPU could open the Spout texture");
        for i in 0.. {
            let Ok(adapter) = (unsafe { factory.EnumAdapters1(i) }) else { break };
            let mut device = None;
            let mut context = None;
            let created = unsafe {
                D3D11CreateDevice(
                    &adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
            };
            if let Err(e) = created {
                last_err = e.into();
                continue;
            }
            let (device, context) = (device.unwrap(), context.unwrap());
            match open_shared(&device, info.share_handle) {
                Ok(shared) => {
                    let mutex = unsafe {
                        OpenMutexW(
                            SYNCHRONIZATION_SYNCHRONIZE,
                            false,
                            &HSTRING::from(format!("{name}_SpoutAccessMutex")),
                        )
                        .ok()
                    };
                    let luid = unsafe { adapter.GetDesc1()? }.AdapterLuid;
                    let mut rx = Self {
                        name: name.to_string(),
                        info,
                        adapter_luid: (luid.LowPart, luid.HighPart),
                        device,
                        context,
                        shared,
                        staging: Vec::new(),
                        next: 0,
                        filled: 0,
                        mutex,
                        bytes_per_pixel,
                    };
                    rx.make_staging()?;
                    return Ok(rx);
                }
                Err(e) => last_err = e,
            }
        }
        Err(last_err)
    }

    fn make_staging(&mut self) -> Result<()> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { self.shared.GetDesc(&mut desc) };
        desc.Usage = D3D11_USAGE_STAGING;
        desc.BindFlags = 0;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        desc.MiscFlags = 0;
        desc.MipLevels = 1;
        desc.ArraySize = 1;
        self.staging.clear();
        for _ in 0..3 {
            let mut tex = None;
            unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut tex))? };
            self.staging.push(tex.unwrap());
        }
        self.next = 0;
        self.filled = 0;
        Ok(())
    }

    pub fn refresh(&mut self) -> Result<()> {
        let info = sender_info(&self.name).ok_or_else(|| anyhow!("Spout sender closed"))?;
        if info == self.info {
            return Ok(());
        }
        if (info.width, info.height, info.format) != (self.info.width, self.info.height, self.info.format) {
            bail!(
                "Spout size changed from {}x{} to {}x{}",
                self.info.width, self.info.height, info.width, info.height
            );
        }
        self.shared = open_shared(&self.device, info.share_handle)?;
        self.info = info;
        Ok(())
    }

    pub fn capture(&mut self, out: &mut Vec<u8>) -> Result<bool> {
        let dst = &self.staging[self.next];
        if let Some(m) = self.mutex {
            let r = unsafe { WaitForSingleObject(m, 8) };
            if r == WAIT_ABANDONED {
                unsafe { let _ = ReleaseMutex(m); }
                return Ok(false);
            }
            if r != WAIT_OBJECT_0 {
                return Ok(false);
            }
        }
        unsafe { self.context.CopyResource(dst, &self.shared) };
        if let Some(m) = self.mutex {
            unsafe { let _ = ReleaseMutex(m); }
        }
        unsafe { self.context.Flush() };
        self.next = (self.next + 1) % self.staging.len();
        if self.filled < self.staging.len() - 1 {
            self.filled += 1;
            return Ok(false);
        }
        let src = &self.staging[self.next];
        let row = (self.info.width * self.bytes_per_pixel) as usize;
        let rows = self.info.height as usize;
        out.resize(row * rows, 0);
        unsafe {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(src, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .context("map staging texture")?;
            let base = mapped.pData as *const u8;
            let pitch = mapped.RowPitch as usize;
            for y in 0..rows {
                std::ptr::copy_nonoverlapping(base.add(y * pitch), out.as_mut_ptr().add(y * row), row);
            }
            self.context.Unmap(src, 0);
        }
        Ok(true)
    }
}

unsafe impl Send for Receiver {}

impl Drop for Receiver {
    fn drop(&mut self) {
        if let Some(m) = self.mutex.take() {
            unsafe { let _ = CloseHandle(m); }
        }
    }
}

pub fn pick_encoder_adapter(render_luid: (u32, i32)) -> Result<(u32, String)> {
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
    let mut render = None;
    let mut other = None;
    for i in 0.. {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(i) }) else { break };
        let d = unsafe { adapter.GetDesc1()? };
        if d.VendorId != 0x1002 {
            continue;
        }
        let len = d.Description.iter().position(|&c| c == 0).unwrap_or(d.Description.len());
        let name = String::from_utf16_lossy(&d.Description[..len]);
        if (d.AdapterLuid.LowPart, d.AdapterLuid.HighPart) == render_luid {
            render.get_or_insert((i, name));
        } else {
            other.get_or_insert((i, name));
        }
    }
    other.or(render).ok_or_else(|| anyhow!("no AMD GPU found for the AMF encoder"))
}

fn open_shared(device: &ID3D11Device, handle: u32) -> Result<ID3D11Texture2D> {
    unsafe {
        let mut tex: Option<ID3D11Texture2D> = None;
        device.OpenSharedResource(HANDLE(handle as usize as *mut c_void), &mut tex)?;
        tex.ok_or_else(|| anyhow!("OpenSharedResource returned nothing"))
    }
    .map(|t| t.cast().unwrap())
}
