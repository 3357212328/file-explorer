//! Windows Shell integration on a dedicated STA worker thread: icons/
//! thumbnails (IShellItemImageFactory), file operations (IFileOperation
//! with a progress sink), and OLE drag-out (IDataObject/IDropSource).
//! All COM objects are created, used and dropped on that one thread; the
//! UI thread only sends requests and receives finished images/results.
//! Windows crate features: Win32_UI_Shell / Win32_System_Com(+Structured
//! Storage) / Win32_System_Ole / Win32_System_DataExchange /
//! Win32_System_SystemServices / Win32_Graphics_Gdi / Win32_Foundation.

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use eframe::egui;
use windows::Win32::UI::Shell::IFileOperation;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ShellKind {
    Icon,
    Thumb,
}

struct Request {
    nonce: u64,
    path: PathBuf,
    kind: ShellKind,
    px: i32,
}

pub struct Response {
    pub nonce: u64,
    pub path: PathBuf,
    pub kind: ShellKind,
    pub image: Option<Arc<egui::ColorImage>>,
}

/// One clipboard/file item for the operation engine.
pub struct OpItem {
    pub src: PathBuf,
    pub dest: PathBuf,
    pub new_name: Option<String>,
}

pub enum OpJob {
    Copy(Vec<OpItem>),
    Move(Vec<OpItem>),
    /// allow_undo = recycle bin (FOF_ALLOWUNDO); otherwise permanent.
    Delete(Vec<PathBuf>, bool),
}

pub struct OpRequest {
    pub nonce: u64,
    pub label: String,
    pub job: OpJob,
}

/// Engine events back to the UI. `__ENGINE_UNSUPPORTED__` as the sole error
/// is the sentinel for "CoCreateInstance(IFileOperation) failed at startup"
/// — the UI layer then retries the operation with its legacy code path.
pub enum OpProgress {
    EngineReady(bool),
    Update { done: u64, total: u64, label: String },
    Done { nonce: u64, errors: Vec<String>, succeeded: Vec<PathBuf> },
}

enum Work {
    Image(Request),
    Op(OpRequest),
    DragOut(Vec<PathBuf>),
}

pub struct ShellHandle {
    tx: Sender<Work>,
}

impl ShellHandle {
    pub fn request(&self, nonce: u64, path: PathBuf, kind: ShellKind, px: i32) {
        let _ = self.tx.send(Work::Image(Request { nonce, path, kind, px }));
    }

    pub fn file_op(&self, req: OpRequest) {
        let _ = self.tx.send(Work::Op(req));
    }

    pub fn drag_out(&self, paths: Vec<PathBuf>) {
        let _ = self.tx.send(Work::DragOut(paths));
    }

    // NOTE: no abort_op() — IFileOperation has no Abort method (verified in
    // the windows 0.101 method table; cancellation is via the native
    // progress dialog's own Cancel button while PerformOperations runs).
}

/// Spawn the STA worker: (request handle, image responses, op progress).
pub fn spawn() -> (ShellHandle, Receiver<Response>, Receiver<OpProgress>) {
    let (req_tx, req_rx) = channel::<Work>();
    let (resp_tx, resp_rx) = channel::<Response>();
    let (prog_tx, prog_rx) = channel::<OpProgress>();
    std::thread::spawn(move || worker(req_rx, resp_tx, prog_tx));
    (ShellHandle { tx: req_tx }, resp_rx, prog_rx)
}

fn worker(
    req_rx: Receiver<Work>,
    resp_tx: Sender<Response>,
    prog_tx: Sender<OpProgress>,
) {
    unsafe {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    // Feature-detect the file-operation engine once at startup.
    let engine_ok = create_file_operation().is_some();
    if prog_tx.send(OpProgress::EngineReady(engine_ok)).is_err() {
        return;
    }
    loop {
        match req_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(Work::Image(req)) => {
                // A misbehaving thumbnail provider must not kill the worker.
                let image = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    extract(&req.path, req.kind, req.px)
                }))
                .ok()
                .flatten();
                let resp = Response {
                    nonce: req.nonce,
                    path: req.path,
                    kind: req.kind,
                    image,
                };
                if resp_tx.send(resp).is_err() {
                    break; // UI side gone
                }
            }
            Ok(Work::Op(req)) => {
                if !engine_ok {
                    let _ = prog_tx.send(OpProgress::Done {
                        nonce: req.nonce,
                        errors: vec!["__ENGINE_UNSUPPORTED__".to_string()],
                        succeeded: Vec::new(),
                    });
                    continue;
                }
                let nonce = req.nonce;
                let (errors, succeeded) =
                    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        run_op_engine(&req, &prog_tx)
                    })) {
                        Ok(v) => v,
                        Err(_) => (vec!["文件操作异常中断".to_string()], Vec::new()),
                    };
                let _ = prog_tx.send(OpProgress::Done { nonce, errors, succeeded });
            }
            Ok(Work::DragOut(paths)) => {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    do_drag_out(paths);
                }));
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    unsafe {
        use windows::Win32::System::Com::CoUninitialize;
        CoUninitialize();
    }
}

fn create_file_operation() -> Option<IFileOperation> {
    use windows::core::IUnknown;
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
    use windows::Win32::UI::Shell::FileOperation;
    let clsid = FileOperation;
    unsafe { CoCreateInstance(&raw const clsid, None::<&IUnknown>, CLSCTX_ALL) }.ok()
}

fn shell_item_from(path: &Path) -> Option<windows::Win32::UI::Shell::IShellItem> {
    use windows::core::PCWSTR;
    use windows::Win32::UI::Shell::{IShellItem, SHCreateItemFromParsingName};
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    unsafe { SHCreateItemFromParsingName(PCWSTR::from_raw(wide.as_ptr()), None::<&windows::Win32::System::Com::IBindCtx>) }
        .ok()
}

fn shell_item_path(item: &windows::Win32::UI::Shell::IShellItem) -> PathBuf {
    use windows::Win32::UI::Shell::SIGDN_FILESYSPATH;
    match unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) } {
        Ok(pw) => {
            let s = unsafe { pw.to_string() }.unwrap_or_default();
            unsafe {
                use windows::Win32::System::Com::CoTaskMemFree;
                CoTaskMemFree(Some(pw.as_ptr() as *const c_void));
            }
            PathBuf::from(s)
        }
        Err(_) => PathBuf::new(),
    }
}

// ---------------------------------------------------------------------------
// IFileOperation engine

struct SinkInner {
    tx: Sender<OpProgress>,
    label: String,
    // (item path, error message if it failed)
    results: Mutex<Vec<(PathBuf, Option<String>)>>,
}

#[windows::core::implement(windows::Win32::UI::Shell::IFileOperationProgressSink)]
struct ProgressSink {
    inner: Arc<SinkInner>,
}

impl ProgressSink {
    fn record(&self, item: &windows::core::Ref<windows::Win32::UI::Shell::IShellItem>, hr: windows::core::HRESULT) {
        let path = item
            .as_ref()
            .map(shell_item_path)
            .unwrap_or_default();
        let err = if hr.is_ok() {
            None
        } else {
            Some(format!("{}: {hr}", path.display()))
        };
        self.inner.results.lock().unwrap().push((path, err));
    }
}

impl windows::Win32::UI::Shell::IFileOperationProgressSink_Impl for ProgressSink_Impl {
    fn StartOperations(&self) -> windows::core::Result<()> {
        Ok(())
    }
    fn FinishOperations(&self, _hrresult: windows::core::HRESULT) -> windows::core::Result<()> {
        Ok(())
    }
    fn PreRenameItem(&self, _dwflags: u32, _psiitem: windows::core::Ref<windows::Win32::UI::Shell::IShellItem>, _psznewname: &windows::core::PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }
    fn PostRenameItem(&self, _dwflags: u32, psiitem: windows::core::Ref<windows::Win32::UI::Shell::IShellItem>, _psznewname: &windows::core::PCWSTR, hrrename: windows::core::HRESULT, _psinewlycreated: windows::core::Ref<windows::Win32::UI::Shell::IShellItem>) -> windows::core::Result<()> {
        self.record(&psiitem, hrrename);
        Ok(())
    }
    fn PreMoveItem(&self, _dwflags: u32, _psiitem: windows::core::Ref<windows::Win32::UI::Shell::IShellItem>, _psidestinationfolder: windows::core::Ref<windows::Win32::UI::Shell::IShellItem>, _psznewname: &windows::core::PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }
    fn PostMoveItem(&self, _dwflags: u32, psiitem: windows::core::Ref<windows::Win32::UI::Shell::IShellItem>, _psidestinationfolder: windows::core::Ref<windows::Win32::UI::Shell::IShellItem>, _psznewname: &windows::core::PCWSTR, hrmove: windows::core::HRESULT, _psinewlycreated: windows::core::Ref<windows::Win32::UI::Shell::IShellItem>) -> windows::core::Result<()> {
        self.record(&psiitem, hrmove);
        Ok(())
    }
    fn PreCopyItem(&self, _dwflags: u32, _psiitem: windows::core::Ref<windows::Win32::UI::Shell::IShellItem>, _psidestinationfolder: windows::core::Ref<windows::Win32::UI::Shell::IShellItem>, _psznewname: &windows::core::PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }
    fn PostCopyItem(&self, _dwflags: u32, psiitem: windows::core::Ref<windows::Win32::UI::Shell::IShellItem>, _psidestinationfolder: windows::core::Ref<windows::Win32::UI::Shell::IShellItem>, _psznewname: &windows::core::PCWSTR, hrcopy: windows::core::HRESULT, _psinewlycreated: windows::core::Ref<windows::Win32::UI::Shell::IShellItem>) -> windows::core::Result<()> {
        self.record(&psiitem, hrcopy);
        Ok(())
    }
    fn PreDeleteItem(&self, _dwflags: u32, _psiitem: windows::core::Ref<windows::Win32::UI::Shell::IShellItem>) -> windows::core::Result<()> {
        Ok(())
    }
    fn PostDeleteItem(&self, _dwflags: u32, psiitem: windows::core::Ref<windows::Win32::UI::Shell::IShellItem>, hrdelete: windows::core::HRESULT, _psinewlycreated: windows::core::Ref<windows::Win32::UI::Shell::IShellItem>) -> windows::core::Result<()> {
        self.record(&psiitem, hrdelete);
        Ok(())
    }
    fn PreNewItem(&self, _dwflags: u32, _psidestinationfolder: windows::core::Ref<windows::Win32::UI::Shell::IShellItem>, _psznewname: &windows::core::PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }
    fn PostNewItem(&self, _dwflags: u32, _psidestinationfolder: windows::core::Ref<windows::Win32::UI::Shell::IShellItem>, _psznewname: &windows::core::PCWSTR, _psztemplatename: &windows::core::PCWSTR, _dwfileattributes: u32, _hrnew: windows::core::HRESULT, _psinewitem: windows::core::Ref<windows::Win32::UI::Shell::IShellItem>) -> windows::core::Result<()> {
        Ok(())
    }
    fn UpdateProgress(&self, iworktotal: u32, iworksofar: u32) -> windows::core::Result<()> {
        let _ = self.inner.tx.send(OpProgress::Update {
            done: iworksofar as u64,
            total: iworktotal as u64,
            label: self.inner.label.clone(),
        });
        Ok(())
    }
    fn ResetTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }
    fn PauseTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }
    fn ResumeTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }
}

fn run_op_engine(
    req: &OpRequest,
    prog_tx: &Sender<OpProgress>,
) -> (Vec<String>, Vec<PathBuf>) {
    use windows::core::PCWSTR;
    use windows::Win32::UI::Shell::{
        IFileOperationProgressSink, FILEOPERATION_FLAGS, FOFX_EARLYFAILURE, FOF_ALLOWUNDO,
    };

    let mut errors: Vec<String> = Vec::new();
    let mut succeeded: Vec<PathBuf> = Vec::new();
    let Some(op) = create_file_operation() else {
        errors.push("无法创建文件操作引擎".to_string());
        return (errors, succeeded);
    };
    // Flags: copy/move abort on first failure (matches the legacy engine);
    // delete collects per-item errors. Native dialogs stay enabled (no
    // FOF_NOCONFIRMATION / FOF_NO_UI) so conflicts ask the user, Explorer-style.
    let mut flags = FILEOPERATION_FLAGS(0);
    match &req.job {
        OpJob::Copy(_) | OpJob::Move(_) => flags.0 |= FOFX_EARLYFAILURE.0,
        OpJob::Delete(_, allow_undo) => {
            if *allow_undo {
                flags.0 |= FOF_ALLOWUNDO.0;
            }
        }
    }
    let _ = unsafe { op.SetOperationFlags(flags) };

    let inner = Arc::new(SinkInner {
        tx: prog_tx.clone(),
        label: req.label.clone(),
        results: Mutex::new(Vec::new()),
    });
    let sink: IFileOperationProgressSink = ProgressSink { inner: inner.clone() }.into();

    let queue_item = |src: &Path, dest: Option<&Path>, new_name: &Option<String>, op: &IFileOperation, sink: &IFileOperationProgressSink, errors: &mut Vec<String>, is_copy: Option<bool>| {
        let Some(src_item) = shell_item_from(src) else {
            errors.push(format!("{}: 无法打开项目", src.display()));
            return;
        };
        let r = match is_copy {
            Some(true) => {
                let Some(dest_item) = dest.and_then(|d| shell_item_from(d)) else {
                    errors.push(format!("{}: 目标文件夹不存在", src.display()));
                    return;
                };
                let name_wide: Vec<u16> = new_name.as_deref().map(|n| n.encode_utf16().chain(std::iter::once(0)).collect()).unwrap_or_default();
                let pcw = if new_name.is_some() { PCWSTR::from_raw(name_wide.as_ptr()) } else { PCWSTR::null() };
                unsafe { op.CopyItem(&src_item, &dest_item, pcw, sink) }
            }
            Some(false) => {
                let Some(dest_item) = dest.and_then(|d| shell_item_from(d)) else {
                    errors.push(format!("{}: 目标文件夹不存在", src.display()));
                    return;
                };
                let name_wide: Vec<u16> = new_name.as_deref().map(|n| n.encode_utf16().chain(std::iter::once(0)).collect()).unwrap_or_default();
                let pcw = if new_name.is_some() { PCWSTR::from_raw(name_wide.as_ptr()) } else { PCWSTR::null() };
                unsafe { op.MoveItem(&src_item, &dest_item, pcw, sink) }
            }
            None => unsafe { op.DeleteItem(&src_item, sink) },
        };
        if let Err(e) = r {
            errors.push(format!("{}: {e}", src.display()));
        }
    };

    match &req.job {
        OpJob::Copy(items) => {
            for it in items {
                queue_item(&it.src, Some(&it.dest), &it.new_name, &op, &sink, &mut errors, Some(true));
            }
        }
        OpJob::Move(items) => {
            for it in items {
                queue_item(&it.src, Some(&it.dest), &it.new_name, &op, &sink, &mut errors, Some(false));
            }
        }
        OpJob::Delete(paths, _) => {
            for p in paths {
                queue_item(p, None, &None, &op, &sink, &mut errors, None);
            }
        }
    }

    // Blocks and pumps messages on this STA thread; native progress/conflict
    // UI appears here. Our sink feeds the egui progress window meanwhile.
    let perf = unsafe { op.PerformOperations() };
    if let Err(e) = perf {
        errors.push(format!("文件操作中断: {e}"));
    }
    let results = inner.results.lock().unwrap();
    let mut seen_ok: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    for (path, err) in results.iter() {
        match err {
            Some(msg) => {
                if !errors.contains(msg) {
                    errors.push(msg.clone());
                }
            }
            None => {
                if seen_ok.insert(path.clone()) {
                    succeeded.push(path.clone());
                }
            }
        }
    }
    (errors, succeeded)
}

// ---------------------------------------------------------------------------
// OLE drag-out (IDataObject + IDropSource, DoDragDrop on the STA thread)

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GlobalAlloc(flags: u32, bytes: usize) -> *mut c_void;
    fn GlobalLock(mem: *mut c_void) -> *mut c_void;
    fn GlobalUnlock(mem: *mut c_void) -> i32;
}

fn hglobal_from_bytes(bytes: &[u8]) -> Option<*mut c_void> {
    unsafe {
        let h = GlobalAlloc(0x0002, bytes.len().max(1)); // GMEM_MOVEABLE
        if h.is_null() {
            return None;
        }
        let p = GlobalLock(h);
        if p.is_null() {
            return None;
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p as *mut u8, bytes.len());
        let _ = GlobalUnlock(h);
        Some(h)
    }
}

fn hdrop_bytes(paths: &[PathBuf]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&20u32.to_le_bytes()); // pFiles
    out.extend_from_slice(&0i32.to_le_bytes()); // pt.x
    out.extend_from_slice(&0i32.to_le_bytes()); // pt.y
    out.extend_from_slice(&0i32.to_le_bytes()); // fNC
    out.extend_from_slice(&1i32.to_le_bytes()); // fWide
    for p in paths {
        for w in p.as_os_str().encode_wide().chain(std::iter::once(0)) {
            out.extend_from_slice(&w.to_le_bytes());
        }
    }
    out.extend_from_slice(&0u16.to_le_bytes()); // final extra NUL
    out
}

fn preferred_format() -> u16 {
    static F: OnceLock<u16> = OnceLock::new();
    *F.get_or_init(|| {
        use windows::core::PCWSTR;
        let wide: Vec<u16> = "CFSTR_PREFERREDDROPEFFECT".encode_utf16().chain(std::iter::once(0)).collect();
        unsafe { windows::Win32::System::DataExchange::RegisterClipboardFormatW(PCWSTR::from_raw(wide.as_ptr())) as u16 }
    })
}

fn format_supported(fe: &windows::Win32::System::Com::FORMATETC) -> bool {
    use windows::Win32::System::Com::{DVASPECT_CONTENT, TYMED_HGLOBAL};
    use windows::Win32::System::Ole::CF_HDROP;
    fe.dwAspect == DVASPECT_CONTENT.0 as u32
        && (fe.tymed & TYMED_HGLOBAL.0 as u32) != 0
        && (fe.cfFormat == CF_HDROP.0 || fe.cfFormat == preferred_format())
}

#[windows::core::implement(windows::Win32::System::Com::IDataObject)]
struct DragData {
    paths: Vec<PathBuf>,
}

impl windows::Win32::System::Com::IDataObject_Impl for DragData_Impl {
    fn GetData(&self, pformatetcin: *const windows::Win32::System::Com::FORMATETC) -> windows::core::Result<windows::Win32::System::Com::STGMEDIUM> {
        use windows::Win32::Foundation::{DV_E_FORMATETC, HGLOBAL};
        use windows::Win32::System::Com::{STGMEDIUM, TYMED_HGLOBAL};
        use windows::Win32::System::Ole::{CF_HDROP, DROPEFFECT_COPY};
        let fe = unsafe { &*pformatetcin };
        if !format_supported(fe) {
            return Err(windows::core::Error::from_hresult(DV_E_FORMATETC));
        }
        let bytes: Vec<u8> = if fe.cfFormat == CF_HDROP.0 {
            hdrop_bytes(&self.paths)
        } else {
            DROPEFFECT_COPY.0.to_le_bytes().to_vec()
        };
        let handle = hglobal_from_bytes(&bytes)
            .ok_or_else(|| windows::core::Error::from_hresult(windows::Win32::Foundation::E_OUTOFMEMORY))?;
        let mut medium = STGMEDIUM::default();
        medium.tymed = TYMED_HGLOBAL.0 as u32;
        unsafe { medium.u.hGlobal = HGLOBAL(handle) };
        Ok(medium)
    }
    fn GetDataHere(&self, _pformatetc: *const windows::Win32::System::Com::FORMATETC, _pmedium: *mut windows::Win32::System::Com::STGMEDIUM) -> windows::core::Result<()> {
        Err(windows::core::Error::from_hresult(windows::Win32::Foundation::STG_E_INVALIDFUNCTION))
    }
    fn QueryGetData(&self, pformatetc: *const windows::Win32::System::Com::FORMATETC) -> windows::core::HRESULT {
        use windows::Win32::Foundation::DV_E_FORMATETC;
        let fe = unsafe { &*pformatetc };
        if format_supported(fe) {
            windows::core::HRESULT(0)
        } else {
            DV_E_FORMATETC
        }
    }
    fn GetCanonicalFormatEtc(&self, _pformatectin: *const windows::Win32::System::Com::FORMATETC, _pformatetcout: *mut windows::Win32::System::Com::FORMATETC) -> windows::core::HRESULT {
        windows::Win32::Foundation::DV_E_FORMATETC
    }
    fn SetData(&self, _pformatetc: *const windows::Win32::System::Com::FORMATETC, _pmedium: *const windows::Win32::System::Com::STGMEDIUM, _frelease: windows_core::BOOL) -> windows::core::Result<()> {
        Err(windows::core::Error::from_hresult(windows::Win32::Foundation::STG_E_INVALIDFUNCTION))
    }
    fn EnumFormatEtc(&self, dwdirection: u32) -> windows::core::Result<windows::Win32::System::Com::IEnumFORMATETC> {
        // DATADIR_GET == 1
        if dwdirection != 1 {
            return Err(windows::core::Error::from_hresult(windows::core::HRESULT(-2147467263)));
        }
        use windows::Win32::System::Ole::CF_HDROP;
        let e: windows::Win32::System::Com::IEnumFORMATETC = FormatEnum {
            all: vec![CF_HDROP.0, preferred_format()],
            pos: Mutex::new(0),
        }
        .into();
        Ok(e)
    }
    fn DAdvise(&self, _pformatetc: *const windows::Win32::System::Com::FORMATETC, _advf: u32, _padvsink: windows::core::Ref<windows::Win32::System::Com::IAdviseSink>) -> windows::core::Result<u32> {
        Err(windows::core::Error::from_hresult(windows::core::HRESULT(-2147467263)))
    }
    fn DUnadvise(&self, _dwconnection: u32) -> windows::core::Result<()> {
        Err(windows::core::Error::from_hresult(windows::core::HRESULT(-2147467263)))
    }
    fn EnumDAdvise(&self) -> windows::core::Result<windows::Win32::System::Com::IEnumSTATDATA> {
        Err(windows::core::Error::from_hresult(windows::core::HRESULT(-2147467263)))
    }
}

#[windows::core::implement(windows::Win32::System::Com::IEnumFORMATETC)]
struct FormatEnum {
    // Clipboard format ids only: FORMATETC itself holds a raw pointer and
    // is not Send/Sync, which the implement macro requires.
    all: Vec<u16>,
    pos: Mutex<usize>,
}

impl windows::Win32::System::Com::IEnumFORMATETC_Impl for FormatEnum_Impl {
    fn Next(&self, celt: u32, rgelt: *mut windows::Win32::System::Com::FORMATETC, pceltfetched: *mut u32) -> windows::core::HRESULT {
        use windows::Win32::System::Com::{DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL};
        let mut pos = self.pos.lock().unwrap();
        let mut fetched = 0u32;
        while fetched < celt && *pos < self.all.len() {
            let fe = FORMATETC {
                cfFormat: self.all[*pos],
                ptd: std::ptr::null_mut(),
                dwAspect: DVASPECT_CONTENT.0 as u32,
                lindex: -1,
                tymed: TYMED_HGLOBAL.0 as u32,
            };
            unsafe { *rgelt.add(fetched as usize) = fe; }
            *pos += 1;
            fetched += 1;
        }
        if !pceltfetched.is_null() {
            unsafe { *pceltfetched = fetched; }
        }
        if fetched == celt {
            windows::core::HRESULT(0)
        } else {
            windows::core::HRESULT(1) // S_FALSE
        }
    }
    fn Skip(&self, celt: u32) -> windows::core::Result<()> {
        let mut pos = self.pos.lock().unwrap();
        if (*pos as u64 + celt as u64) > self.all.len() as u64 {
            return Err(windows::core::Error::from_hresult(windows::core::HRESULT(1)));
        }
        *pos += celt as usize;
        Ok(())
    }
    fn Reset(&self) -> windows::core::Result<()> {
        *self.pos.lock().unwrap() = 0;
        Ok(())
    }
    fn Clone(&self) -> windows::core::Result<windows::Win32::System::Com::IEnumFORMATETC> {
        let e: windows::Win32::System::Com::IEnumFORMATETC = FormatEnum {
            all: self.all.clone(),
            pos: Mutex::new(*self.pos.lock().unwrap()),
        }
        .into();
        Ok(e)
    }
}

#[windows::core::implement(windows::Win32::System::Ole::IDropSource)]
struct DragSource;

impl windows::Win32::System::Ole::IDropSource_Impl for DragSource_Impl {
    fn QueryContinueDrag(&self, fescapepressed: windows_core::BOOL, grfkeystate: windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS) -> windows::core::HRESULT {
        use windows::Win32::Foundation::{DRAGDROP_S_CANCEL, DRAGDROP_S_DROP};
        use windows::Win32::System::SystemServices::MK_LBUTTON;
        if fescapepressed.as_bool() {
            DRAGDROP_S_CANCEL
        } else if grfkeystate.0 & MK_LBUTTON.0 == 0 {
            DRAGDROP_S_DROP
        } else {
            windows::core::HRESULT(0) // S_OK: keep dragging
        }
    }
    fn GiveFeedback(&self, _dweffect: windows::Win32::System::Ole::DROPEFFECT) -> windows::core::HRESULT {
        windows::core::HRESULT(0) // default cursor visuals
    }
}

fn do_drag_out(paths: Vec<PathBuf>) {
    use windows::Win32::System::Com::IDataObject;
    use windows::Win32::System::Ole::{DoDragDrop, IDropSource, DROPEFFECT_COPY, DROPEFFECT_MOVE, DROPEFFECT};
    if paths.is_empty() {
        return;
    }
    let data: IDataObject = DragData { paths }.into();
    let source: IDropSource = DragSource.into();
    let mut effect = DROPEFFECT(0);
    let _ = unsafe { DoDragDrop(&data, &source, DROPEFFECT_COPY | DROPEFFECT_MOVE, &mut effect) };
    // Result intentionally ignored this batch: if the target performed a
    // MOVE, sources are NOT deleted here (declared limitation).
}

// ---------------------------------------------------------------------------
// Icon/thumbnail extraction (unchanged from 4a)

pub fn extract(path: &Path, kind: ShellKind, px: i32) -> Option<Arc<egui::ColorImage>> {
    use windows::core::Interface;
    use windows::Win32::Foundation::SIZE;
    use windows::Win32::UI::Shell::{
        IShellItemImageFactory, SIIGBF_BIGGERSIZEOK, SIIGBF_ICONONLY, SIIGBF_THUMBNAILONLY,
    };

    let item = shell_item_from(path)?;
    let factory: IShellItemImageFactory = item.cast().ok()?;
    let flags = match kind {
        ShellKind::Thumb => SIIGBF_THUMBNAILONLY | SIIGBF_BIGGERSIZEOK,
        ShellKind::Icon => SIIGBF_ICONONLY | SIIGBF_BIGGERSIZEOK,
    };
    let hbmp = unsafe { factory.GetImage(SIZE { cx: px, cy: px }, flags) }.ok()?;
    let image = dib_to_rgba(hbmp);
    unsafe {
        use windows::Win32::Graphics::Gdi::{DeleteObject, HGDIOBJ};
        let _ = DeleteObject(HGDIOBJ(hbmp.0));
    }
    image
}

/// HBITMAP → top-down 32bpp RGBA ColorImage (BGRA swapped, unpremultiplied).
fn dib_to_rgba(hbmp: windows::Win32::Graphics::Gdi::HBITMAP) -> Option<Arc<egui::ColorImage>> {
    use windows::Win32::Graphics::Gdi::*;

    let hdc = unsafe { GetDC(None) };
    if hdc.0.is_null() {
        return None;
    }
    // Actual bitmap dimensions via GetObjectW.
    let mut bm = BITMAP::default();
    let got = unsafe {
        GetObjectW(
            HGDIOBJ(hbmp.0),
            std::mem::size_of::<BITMAP>() as i32,
            Some(&mut bm as *mut BITMAP as *mut c_void),
        )
    };
    if got == 0 {
        unsafe { let _ = ReleaseDC(None, hdc); }
        return None;
    }
    let (w, h) = (bm.bmWidth, bm.bmHeight.abs());
    let mut bmi = BITMAPINFO::default();
    bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
    bmi.bmiHeader.biWidth = w;
    bmi.bmiHeader.biPlanes = 1;
    bmi.bmiHeader.biBitCount = 32;
    bmi.bmiHeader.biCompression = BI_RGB.0;
    if w <= 0 || h <= 0 || w > 4096 || h > 4096 {
        unsafe { let _ = ReleaseDC(None, hdc); }
        return None;
    }
    bmi.bmiHeader.biHeight = -h; // top-down
    let mut buf = vec![0u8; (w * h * 4) as usize];
    let lines = unsafe {
        GetDIBits(
            hdc,
            hbmp,
            0,
            h as u32,
            Some(buf.as_mut_ptr() as *mut c_void),
            &mut bmi as *mut BITMAPINFO,
            DIB_RGB_COLORS,
        )
    };
    unsafe { let _ = ReleaseDC(None, hdc); }
    if lines == 0 {
        return None;
    }
    // BGRA (premultiplied) -> RGBA (straight alpha when a is partial).
    for px in buf.chunks_exact_mut(4) {
        let (b, g, r, a) = (px[0], px[1], px[2], px[3]);
        let (r, g, b) = if a > 0 && a < 255 {
            let un = |c: u8| ((c as u32 * 255) / a as u32).min(255) as u8;
            (un(r), un(g), un(b))
        } else {
            (r, g, b)
        };
        px[0] = r;
        px[1] = g;
        px[2] = b;
    }
    Some(Arc::new(egui::ColorImage::from_rgba_unmultiplied(
        [w as usize, h as usize],
        &buf,
    )))
}
