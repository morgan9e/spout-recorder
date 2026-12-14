use std::ffi::c_void;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE, HMODULE, INVALID_HANDLE_VALUE};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::IDXGIResource;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};
use windows::core::{HSTRING, Interface};

const NAME: &str = "VRChat Test";
const W: u32 = 1920;
const H: u32 = 1080;

fn map(name: &str, size: u32) -> (HANDLE, *mut u8) {
    unsafe {
        let h = CreateFileMappingW(INVALID_HANDLE_VALUE, None, PAGE_READWRITE, 0, size, &HSTRING::from(name)).unwrap();
        let v = MapViewOfFile(h, FILE_MAP_ALL_ACCESS, 0, 0, 0);
        (h, v.Value as *mut u8)
    }
}

fn main() {
    let secs: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(10);
    unsafe {
        let (mut dev, mut ctx) = (None, None);
        D3D11CreateDevice(None, D3D_DRIVER_TYPE_HARDWARE, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None, D3D11_SDK_VERSION, Some(&mut dev), None, Some(&mut ctx)).unwrap();
        let (dev, ctx): (ID3D11Device, ID3D11DeviceContext) = (dev.unwrap(), ctx.unwrap());
        let desc = D3D11_TEXTURE2D_DESC {
            Width: W, Height: H, MipLevels: 1, ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: D3D11_RESOURCE_MISC_SHARED.0 as u32,
        };
        let mut tex = None;
        dev.CreateTexture2D(&desc, None, Some(&mut tex)).unwrap();
        let tex = tex.unwrap();
        let share = tex.cast::<IDXGIResource>().unwrap().GetSharedHandle().unwrap();

        let (info_h, info) = map(NAME, 280);
        let fields = [share.0 as usize as u32, W, H, DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32, 0];
        std::ptr::copy_nonoverlapping(fields.as_ptr() as *const u8, info, 20);
        let (names_h, names) = map("SpoutSenderNames", 64 * 256);
        let mut slot = 0;
        while slot < 64 && *names.add(slot * 256) != 0 { slot += 1; }
        std::ptr::copy_nonoverlapping(NAME.as_ptr(), names.add(slot * 256), NAME.len());
        *names.add(slot * 256 + NAME.len()) = 0;
        if slot + 1 < 64 { *names.add((slot + 1) * 256) = 0; }
        let mutex = CreateMutexW(None, false, &HSTRING::from(format!("{NAME}_SpoutAccessMutex"))).unwrap();
        println!("sending '{NAME}' {W}x{H} for {secs}s (slot {slot})");

        let mut px = vec![0u8; (W * H * 4) as usize];
        let start = Instant::now();
        let mut n: u32 = 0;
        while start.elapsed() < Duration::from_secs(secs) {
            let bar = (n * 8) % W;
            for y in 0..H {
                for x in 0..W {
                    let i = ((y * W + x) * 4) as usize;
                    let white = x >= bar && x < bar + 32;
                    px[i] = if white { 255 } else { (x * 255 / W) as u8 };
                    px[i + 1] = if white { 255 } else { (y * 255 / H) as u8 };
                    px[i + 2] = if white { 255 } else { (n % 256) as u8 };
                    px[i + 3] = 255;
                }
            }
            WaitForSingleObject(mutex, 67);
            ctx.UpdateSubresource(&tex, 0, None, px.as_ptr() as *const c_void, W * 4, 0);
            ctx.Flush();
            let _ = ReleaseMutex(mutex);
            n += 1;
            let next = start + Duration::from_secs_f64(n as f64 / 60.0);
            if let Some(d) = next.checked_duration_since(Instant::now()) { std::thread::sleep(d); }
        }

        let mut list: Vec<Vec<u8>> = (0..64)
            .map(|i| std::slice::from_raw_parts(names.add(i * 256), 256).to_vec())
            .take_while(|s| s[0] != 0)
            .filter(|s| &s[..NAME.len() + 1] != [NAME.as_bytes(), &[0]].concat().as_slice())
            .collect();
        list.resize(64, vec![0; 256]);
        for (i, s) in list.iter().enumerate() {
            std::ptr::copy_nonoverlapping(s.as_ptr(), names.add(i * 256), 256);
        }
        println!("sent {n} frames, unregistered");
        let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: info as *mut c_void });
        let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: names as *mut c_void });
        let _ = CloseHandle(info_h);
        let _ = CloseHandle(names_h);
        let _ = CloseHandle(mutex);
    }
}
