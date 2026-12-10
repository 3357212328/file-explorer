//! Windows clipboard file interop (CF_HDROP), hand-rolled FFI — no new crate.

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::OnceLock;

const CF_HDROP: u32 = 15;
const GMEM_MOVEABLE: u32 = 0x0002;

#[link(name = "user32")]
unsafe extern "system" {
    fn OpenClipboard(_hwnd: *const c_void) -> i32;
    fn CloseClipboard() -> i32;
    fn EmptyClipboard() -> i32;
    fn IsClipboardFormatAvailable(format: u32) -> i32;
    fn GetClipboardData(format: u32) -> *mut c_void;
    fn SetClipboardData(format: u32, data: *mut c_void) -> *mut c_void;
    fn RegisterClipboardFormatW(name: *const u16) -> u32;
}
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GlobalAlloc(flags: u32, bytes: usize) -> *mut c_void;
    fn GlobalLock(mem: *mut c_void) -> *mut c_void;
    fn GlobalUnlock(mem: *mut c_void) -> i32;
    fn GlobalFree(mem: *mut c_void) -> *mut c_void;
    fn GlobalSize(mem: *const c_void) -> usize;
}

fn register_format(name: &str) -> u32 {
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe { RegisterClipboardFormatW(wide.as_ptr()) }
}

fn preferred_format() -> u32 {
    static F: OnceLock<u32> = OnceLock::new();
    *F.get_or_init(|| register_format("CFSTR_PREFERREDDROPEFFECT"))
}

fn performed_format() -> u32 {
    static F: OnceLock<u32> = OnceLock::new();
    *F.get_or_init(|| register_format("CFSTR_PERFORMEDDROPEFFECT"))
}

pub fn get_files() -> Option<(Vec<PathBuf>, bool)> {
    unsafe {
        if OpenClipboard(std::ptr::null()) == 0 {
            return None;
        }
        let result = parse_clipboard();
        CloseClipboard();
        result
    }
}

unsafe fn parse_clipboard() -> Option<(Vec<PathBuf>, bool)> {
    if unsafe { IsClipboardFormatAvailable(CF_HDROP) } == 0 {
        return None;
    }
    let handle = unsafe { GetClipboardData(CF_HDROP) };
    if handle.is_null() {
        return None;
    }
    let ptr = unsafe { GlobalLock(handle) };
    if ptr.is_null() {
        return None;
    }
    // Copy bytes out before unlocking; never hold the lock while returning.
    let size = unsafe { GlobalSize(handle) };
    let bytes: Vec<u8> = if size >= 20 && !ptr.is_null() {
        unsafe { std::slice::from_raw_parts(ptr as *const u8, size) }.to_vec()
    } else {
        Vec::new()
    };
    let _ = unsafe { GlobalUnlock(handle) };
    if bytes.len() < 20 {
        return None;
    }
    let p_files = u32::from_le_bytes(bytes[0..4].try_into().ok()?) as usize;
    let f_wide = i32::from_le_bytes(bytes[16..20].try_into().ok()?) != 0;
    if p_files >= bytes.len() {
        return None;
    }
    let mut paths = Vec::new();
    if f_wide {
        let words: Vec<u16> = bytes[p_files..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        for chunk in words.split(|&w| w == 0) {
            if !chunk.is_empty() {
                paths.push(PathBuf::from(String::from_utf16_lossy(chunk)));
            }
        }
    } else {
        for chunk in bytes[p_files..].split(|&b| b == 0) {
            if !chunk.is_empty() {
                paths.push(PathBuf::from(String::from_utf8_lossy(chunk).into_owned()));
            }
        }
    }
    if paths.is_empty() {
        return None;
    }
    // Cut detection: PREFERREDDROPEFFECT first, else PERFORMEDDROPEFFECT;
    // DWORD & 0xFF == DROPEFFECT_MOVE (2) means cut.
    let mut cut = false;
    for fmt in [preferred_format(), performed_format()] {
        if fmt == 0 || unsafe { IsClipboardFormatAvailable(fmt) } == 0 {
            continue;
        }
        let h = unsafe { GetClipboardData(fmt) };
        if h.is_null() {
            continue;
        }
        let p = unsafe { GlobalLock(h) };
        if p.is_null() {
            continue;
        }
        let v = unsafe { std::slice::from_raw_parts(p as *const u8, 4) }.to_vec();
        if let Ok(arr) = <[u8; 4]>::try_from(&v[..]) {
            cut = u32::from_le_bytes(arr) & 0xFF == 2;
        }
        let _ = unsafe { GlobalUnlock(h) };
        break;
    }
    Some((paths, cut))
}

pub fn set_files(paths: &[PathBuf], cut: bool) -> bool {
    if paths.is_empty() {
        return false;
    }
    unsafe {
        if OpenClipboard(std::ptr::null()) == 0 {
            return false;
        }
        if EmptyClipboard() == 0 {
            CloseClipboard();
            return false;
        }
        let wide: Vec<Vec<u16>> = paths
            .iter()
            .map(|p| p.as_os_str().encode_wide().collect())
            .collect();
        let total = 20 + wide.iter().map(|w| (w.len() + 1) * 2).sum::<usize>() + 2;
        let handle = GlobalAlloc(GMEM_MOVEABLE, total);
        if handle.is_null() {
            CloseClipboard();
            return false;
        }
        let ptr = GlobalLock(handle);
        if ptr.is_null() {
            GlobalFree(handle);
            CloseClipboard();
            return false;
        }
        // DROPFILES header: pFiles=20, pt=(0,0), fNC=0, fWide=1.
        let mut header = [0u8; 20];
        header[0..4].copy_from_slice(&20u32.to_le_bytes());
        header[16..20].copy_from_slice(&1i32.to_le_bytes());
        std::ptr::copy_nonoverlapping(header.as_ptr(), ptr as *mut u8, 20);
        let mut off = 20usize;
        let raw = ptr as *mut u16;
        for w in &wide {
            std::ptr::copy_nonoverlapping(w.as_ptr(), raw.add(off / 2), w.len());
            off += w.len() * 2;
            std::ptr::write(raw.add(off / 2), 0);
            off += 2;
        }
        std::ptr::write(raw.add(off / 2), 0); // final extra NUL
        GlobalUnlock(handle);
        if SetClipboardData(CF_HDROP, handle).is_null() {
            GlobalFree(handle); // ownership not transferred
            CloseClipboard();
            return false;
        }
        // PREFERREDDROPEFFECT: 1 = COPY, 2 = MOVE. On GlobalLock failure
        // free and publish nothing for this format.
        let fmt = preferred_format();
        if fmt != 0 {
            let h = GlobalAlloc(GMEM_MOVEABLE, 4);
            if !h.is_null() {
                let p = GlobalLock(h);
                if p.is_null() {
                    GlobalFree(h);
                } else {
                    std::ptr::write(p as *mut u32, if cut { 2 } else { 1 });
                    GlobalUnlock(h);
                    if SetClipboardData(fmt, h).is_null() {
                        GlobalFree(h);
                    }
                }
            }
        }
        CloseClipboard();
        true
    }
}
