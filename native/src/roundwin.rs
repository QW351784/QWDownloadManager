//! 主窗口/安装器的大圆角外轮廓。
//!
//! Flutter 的 ClipPath 只能裁客户区内容，Windows 的 DWM 仍会在窗口外面
//! 画一圈原生 8px 圆角/边框。这里用 SetWindowRgn 把整个 HWND 的可见区域
//! 改成 34px 圆角矩形；窗口仍是不透明底，不引入透明窗口的逐帧合成开销。
//! 窗口大小变化后需要重新设置。

#[cfg(windows)]
mod win {
    use windows::Win32::Foundation::{BOOL, HWND, LPARAM, RECT};
    use windows::Win32::Graphics::Gdi::{
        CreateRoundRectRgn, DeleteObject, SetWindowRgn, HGDIOBJ, HRGN,
    };
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowRect, GetWindowThreadProcessId, IsWindowVisible, IsZoomed,
    };

    struct Ctx {
        pid: u32,
        best: Option<(HWND, i64)>,
    }

    unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut Ctx);
        let mut pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        if pid != ctx.pid || !unsafe { IsWindowVisible(hwnd) }.as_bool() {
            return BOOL(1);
        }
        let mut rc = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut rc) }.is_err() {
            return BOOL(1);
        }
        let w = (rc.right - rc.left).max(0) as i64;
        let h = (rc.bottom - rc.top).max(0) as i64;
        let area = w * h;
        if area <= 0 {
            return BOOL(1);
        }
        if ctx.best.map_or(true, |(_, a)| area > a) {
            ctx.best = Some((hwnd, area));
        }
        BOOL(1)
    }

    fn find_window() -> Option<HWND> {
        let mut ctx = Ctx {
            pid: std::process::id(),
            best: None,
        };
        unsafe {
            let _ = EnumWindows(Some(enum_cb), LPARAM(&mut ctx as *mut Ctx as isize));
        }
        ctx.best.map(|(h, _)| h)
    }

    fn clear_hwnd(hwnd: HWND) -> bool {
        // 传空 HRGN 表示移除窗口区域，恢复系统默认矩形。
        unsafe { SetWindowRgn(hwnd, HRGN::default(), true) != 0 }
    }

    pub fn apply(radius: i32) -> bool {
        let Some(hwnd) = find_window() else {
            return false;
        };
        // 最大化时不要把屏幕四角切掉，清掉 region 让系统正常铺满。
        if unsafe { IsZoomed(hwnd) }.as_bool() {
            return clear_hwnd(hwnd);
        }
        let mut rc = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut rc) }.is_err() {
            return false;
        }
        let w = rc.right - rc.left;
        let h = rc.bottom - rc.top;
        if w <= 0 || h <= 0 {
            return false;
        }
        // GetWindowRect 返回物理像素；把逻辑半径按窗口 DPI 换算成物理像素。
        let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96) as i32;
        let r = (radius.max(1) * dpi / 96).max(1);
        let rgn = unsafe { CreateRoundRectRgn(0, 0, w + 1, h + 1, r * 2, r * 2) };
        if rgn.0.is_null() {
            return false;
        }
        let ok = unsafe { SetWindowRgn(hwnd, rgn, true) != 0 };
        if !ok {
            // SetWindowRgn 失败时所有权仍在我们这里，必须释放。
            let _ = unsafe { DeleteObject(HGDIOBJ(rgn.0)) };
        }
        ok
    }

    pub fn clear() -> bool {
        find_window().map(clear_hwnd).unwrap_or(false)
    }
}

#[no_mangle]
pub extern "C" fn round_window(radius: i32) -> i32 {
    #[cfg(windows)]
    {
        return if win::apply(radius) { 0 } else { -1 };
    }
    #[cfg(not(windows))]
    {
        let _ = radius;
        -1
    }
}

#[no_mangle]
pub extern "C" fn clear_window_region() -> i32 {
    #[cfg(windows)]
    {
        return if win::clear() { 0 } else { -1 };
    }
    #[cfg(not(windows))]
    {
        -1
    }
}
