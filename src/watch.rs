//! 文件系统实时监听：ReadDirectoryChangesW 递归监视扫描根目录。
//! 目录删除事件由 UI 即时从树上移除；其余变动（新增/修改/改名）防抖后自动重扫。

use std::path::PathBuf;
use std::sync::mpsc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchAction {
    /// 删除 / 重命名旧名：可即时增量移除
    Removed,
    /// 新增 / 修改 / 重命名新名：需要重扫刷新
    Changed,
}

pub struct WatchEvent {
    pub action: WatchAction,
    pub path: PathBuf,
}

pub struct Watcher {
    rx: mpsc::Receiver<WatchEvent>,
    #[cfg(windows)]
    cmd_event: usize, // HANDLE，用于通知监听线程换根
    #[cfg(windows)]
    root: std::sync::Arc<std::sync::Mutex<PathBuf>>,
}

impl Watcher {
    #[cfg(windows)]
    pub fn new(root: PathBuf) -> Self {
        use std::sync::{Arc, Mutex};
        use windows_sys::Win32::System::Threading::CreateEventW;

        let (tx, rx) = mpsc::channel();
        let root = Arc::new(Mutex::new(root));
        let cmd = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        let root2 = root.clone();
        let cmd_addr = cmd as usize;
        std::thread::spawn(move || watch_loop(root2, cmd_addr as *mut _, tx));
        Self {
            rx,
            cmd_event: cmd as usize,
            root,
        }
    }

    #[cfg(not(windows))]
    pub fn new(_root: PathBuf) -> Self {
        let (_tx, rx) = mpsc::channel();
        Self { rx }
    }

    /// 切换监听根目录（换盘 / 重扫时调用）。
    #[cfg(windows)]
    pub fn set_root(&self, root: PathBuf) {
        use windows_sys::Win32::System::Threading::SetEvent;
        *self.root.lock().unwrap() = root;
        unsafe {
            SetEvent(self.cmd_event as *mut _);
        }
    }

    #[cfg(not(windows))]
    pub fn set_root(&self, _root: PathBuf) {}

    pub fn try_recv(&self) -> Option<WatchEvent> {
        self.rx.try_recv().ok()
    }
}

#[cfg(windows)]
fn watch_loop(
    root: std::sync::Arc<std::sync::Mutex<PathBuf>>,
    cmd: *mut std::ffi::c_void,
    tx: mpsc::Sender<WatchEvent>,
) {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_NOTIFY_ENUM_DIR, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, ReadDirectoryChangesW, FILE_ACTION_REMOVED, FILE_ACTION_RENAMED_OLD_NAME,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY,
        FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
        FILE_NOTIFY_CHANGE_SIZE, FILE_NOTIFY_INFORMATION, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
    use windows_sys::Win32::System::Threading::{
        CreateEventW, WaitForMultipleObjects, WaitForSingleObject,
    };

    const FILTER: u32 = FILE_NOTIFY_CHANGE_FILE_NAME
        | FILE_NOTIFY_CHANGE_DIR_NAME
        | FILE_NOTIFY_CHANGE_SIZE
        | FILE_NOTIFY_CHANGE_LAST_WRITE;
    const INFINITE: u32 = u32::MAX;

    'outer: loop {
        let cur_root = root.lock().unwrap().clone();
        let wide: Vec<u16> = cur_root.as_os_str().encode_wide().chain(Some(0)).collect();
        let dir = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_LIST_DIRECTORY,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                std::ptr::null_mut(),
            )
        };
        if dir.is_null() || dir == INVALID_HANDLE_VALUE {
            // 根不可用（盘被拔出等）：等命令或 5 秒后重试
            unsafe {
                WaitForSingleObject(cmd, 5000);
            }
            continue 'outer;
        }
        let ev = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        let mut buf = vec![0u8; 64 * 1024];
        let mut ol: OVERLAPPED = unsafe { std::mem::zeroed() };
        ol.hEvent = ev;

        let mut switch_root = false;
        'inner: loop {
            let ok = unsafe {
                ReadDirectoryChangesW(
                    dir,
                    buf.as_mut_ptr() as *mut _,
                    buf.len() as u32,
                    1, // 递归
                    FILTER,
                    std::ptr::null_mut(),
                    &mut ol,
                    None,
                )
            };
            if ok == 0 {
                break 'inner;
            }
            let handles = [ev, cmd];
            let w = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
            if w == WAIT_OBJECT_0 {
                let mut bytes = 0u32;
                let got = unsafe { GetOverlappedResult(dir, &ol, &mut bytes, 0) };
                if got == 0 {
                    if unsafe { GetLastError() } == ERROR_NOTIFY_ENUM_DIR {
                        // 事件缓冲区溢出：发一条根目录 Changed 兜底，UI 会整体重扫
                        if tx
                            .send(WatchEvent {
                                action: WatchAction::Changed,
                                path: cur_root.clone(),
                            })
                            .is_err()
                        {
                            break 'outer;
                        }
                        continue 'inner;
                    }
                    break 'inner;
                }
                // 解析 FILE_NOTIFY_INFORMATION 记录链
                let mut off = 0usize;
                loop {
                    let rec = unsafe { &*(buf.as_ptr().add(off) as *const FILE_NOTIFY_INFORMATION) };
                    let n = (rec.FileNameLength as usize) / 2;
                    let name = unsafe {
                        String::from_utf16_lossy(std::slice::from_raw_parts(
                            rec.FileName.as_ptr(),
                            n,
                        ))
                    };
                    let action = match rec.Action {
                        FILE_ACTION_REMOVED | FILE_ACTION_RENAMED_OLD_NAME => {
                            WatchAction::Removed
                        }
                        _ => WatchAction::Changed,
                    };
                    if tx
                        .send(WatchEvent {
                            action,
                            path: cur_root.join(&name),
                        })
                        .is_err()
                    {
                        // UI 已退出
                        unsafe {
                            CancelIoEx(dir, std::ptr::null());
                            CloseHandle(dir);
                            CloseHandle(ev);
                        }
                        return;
                    }
                    if rec.NextEntryOffset == 0 {
                        break;
                    }
                    off += rec.NextEntryOffset as usize;
                }
            } else if w == WAIT_OBJECT_0 + 1 {
                switch_root = true; // 换根命令
                break 'inner;
            } else {
                break 'inner;
            }
        }
        unsafe {
            CancelIoEx(dir, std::ptr::null());
            CloseHandle(dir);
            CloseHandle(ev);
        }
        if !switch_root {
            // 句柄失效等异常：小睡后重开，避免忙转
            unsafe {
                WaitForSingleObject(cmd, 2000);
            }
        }
    }
}
