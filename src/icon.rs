//! 从 exe / ico 文件提取 32×32 RGBA 图标（仅 Windows 有效）。

use eframe::egui;

#[cfg(windows)]
pub fn extract_icon_rgba(path: &std::path::Path) -> Option<egui::ColorImage> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Graphics::Gdi::{
        CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC,
        SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
    };
    use windows_sys::Win32::UI::Shell::ExtractIconExW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{DestroyIcon, DrawIconEx, DI_NORMAL};

    const SZ: i32 = 32;

    unsafe {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut hicon = std::ptr::null_mut();
        let n = ExtractIconExW(wide.as_ptr(), 0, &mut hicon, std::ptr::null_mut(), 1);
        if n == 0 || hicon.is_null() {
            return None;
        }

        let screen = GetDC(std::ptr::null_mut());
        let dc = CreateCompatibleDC(screen);
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: SZ,
                biHeight: -SZ, // 顶向下
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..std::mem::zeroed()
            },
            ..std::mem::zeroed()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let bmp = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
        if bmp.is_null() || bits.is_null() {
            DestroyIcon(hicon);
            if !dc.is_null() {
                DeleteDC(dc);
            }
            if !screen.is_null() {
                ReleaseDC(std::ptr::null_mut(), screen);
            }
            return None;
        }
        let old = SelectObject(dc, bmp);
        // 先填成不透明黑底会被图标自己的透明区域覆盖，这里清零即可
        std::ptr::write_bytes(bits, 0, (SZ * SZ * 4) as usize);
        DrawIconEx(dc, 0, 0, hicon, SZ, SZ, 0, std::ptr::null_mut(), DI_NORMAL);

        let raw = std::slice::from_raw_parts(bits as *const u8, (SZ * SZ * 4) as usize);
        let mut rgba = Vec::with_capacity((SZ * SZ * 4) as usize);
        let mut max_alpha = 0u8;
        for px in raw.chunks_exact(4) {
            let (b, g, r, a) = (px[0], px[1], px[2], px[3]);
            max_alpha = max_alpha.max(a);
            rgba.extend_from_slice(&[r, g, b, a]);
        }
        // 部分图标经 DrawIconEx 后 alpha 全 0：按颜色有无补 alpha
        if max_alpha == 0 {
            for px in rgba.chunks_exact_mut(4) {
                px[3] = if px[0] | px[1] | px[2] != 0 { 255 } else { 0 };
            }
        }

        SelectObject(dc, old);
        DeleteObject(bmp);
        DeleteDC(dc);
        if !screen.is_null() {
            ReleaseDC(std::ptr::null_mut(), screen);
        }
        DestroyIcon(hicon);

        Some(egui::ColorImage::from_rgba_unmultiplied(
            [SZ as usize, SZ as usize],
            &rgba,
        ))
    }
}

#[cfg(not(windows))]
pub fn extract_icon_rgba(_path: &std::path::Path) -> Option<egui::ColorImage> {
    None
}
