#![cfg(windows)]
#![windows_subsystem = "windows"]

// ============================================================================
// QiBox —— 轻量应用启动器
// 修复记录：
//   [FIX] apps 目录不存在时自动创建并给出引导，不再静默白屏
//   [FIX] 右键不再直接提权，改为原生上下文菜单
//   [FEAT] 键盘导航：↑↓ 选择、Enter 启动、F5 刷新
//   [FIX] 启动错误不再弹阻塞式 MessageBox，改走 egui 内嵌弹窗
//   [FIX] CoInitializeEx / CoUninitialize 配对
//   [FIX] resolve_lnk 传入真实缓冲区长度，支持长路径
//   [PERF] 搜索词缓存，仅在变化时重新过滤；name_lower 预计算
//   [UX]  网格改用原生 Button，自带 hover / press / focus 反馈
// ============================================================================

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use eframe::egui;
use windows::core::{Interface, PCWSTR};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, GetObjectW, SelectObject, BITMAP,
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HGDIOBJ,
};
use windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, IPersistFile, STGM_READ,
};
use windows::Win32::UI::Shell::{
    IShellLinkW, SHGetFileInfoW, ShellExecuteW, ShellLink, SHFILEINFOW, SHGFI_ICON,
    SHGFI_LARGEICON,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, GetIconInfo, HICON, SW_SHOWNORMAL,
};

// ---------------------------------------------------------------------------
// COM 生命周期守卫：确保 CoUninitialize 一定被调用
// ---------------------------------------------------------------------------
struct ComGuard;
impl ComGuard {
    fn init() -> Self {
        unsafe {
            // 已经在别的线程初始化过时会返回 RPC_E_CHANGED_MODE，忽略即可
            let _ = CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
        }
        Self
    }
}
impl Drop for ComGuard {
    fn drop(&mut self) {
        unsafe { CoUninitialize() }
    }
}

// ---------- 工具 ----------

fn to_wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

/// 图标加载是重活，做成全局缓存：同一路径只解析一次。
/// key = 路径字符串，value = 已上传的纹理 id（这里只缓存 RGBA，纹理在 App 里建）
type IconCache = Arc<Mutex<HashMap<String, Option<Arc<egui::ColorImage>>>>>;

fn search_id() -> egui::Id {
    egui::Id::new("qibox_search")
}

fn rescan_flag() -> egui::Id {
    egui::Id::new("qibox_rescan")
}

// ---------- 数据 ----------

#[derive(Clone)]
struct AppEntry {
    name: String,
    name_lower: String, // 预计算，避免每帧 to_lowercase
    path: PathBuf,      // 实际文件（.exe 或 .lnk）
    target: PathBuf,    // 解析后的启动目标
    is_lnk: bool,
    icon: Option<egui::TextureHandle>,
}

#[derive(PartialEq, Clone, Copy)]
enum ViewMode {
    Grid,
    List,
}

// ---------- 图标 ----------

unsafe fn bitmap_to_rgba(hbm: windows::Win32::Graphics::Gdi::HBITMAP) -> Option<(u32, u32, Vec<u8>)> {
    let mut bm = BITMAP::default();
    let got = GetObjectW(
        HGDIOBJ(hbm.0),
        std::mem::size_of::<BITMAP>() as i32,
        Some(&mut bm as *mut _ as *mut _),
    );
    if got == 0 {
        return None;
    }
    let (w, h) = (bm.bmWidth, bm.bmHeight);
    if w <= 0 || h <= 0 {
        return None;
    }
    let (wu, hu) = (w as u32, h as u32);

    let dc = CreateCompatibleDC(None);
    if dc.0.is_null() {
        return None;
    }
    let old = SelectObject(dc, HGDIOBJ(hbm.0));

    let mut buf = vec![0u8; (wu as usize) * (hu as usize) * 4];
    let mut bi = BITMAPINFO::default();
    bi.bmiHeader = BITMAPINFOHEADER {
        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: w,
        biHeight: -h, // 自上而下
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        ..Default::default()
    };
    let lines = GetDIBits(
        dc,
        hbm,
        0,
        hu,
        Some(buf.as_mut_ptr() as *mut _),
        &mut bi,
        DIB_RGB_COLORS,
    );
    let _ = SelectObject(dc, old);
    let _ = DeleteDC(dc);

    if lines == 0 {
        return None;
    }
    // GDI 给的是 BGRA，转 RGBA
    for px in buf.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    Some((wu, hu, buf))
}

fn hicon_to_rgba(hicon: HICON) -> Option<(u32, u32, Vec<u8>)> {
    unsafe {
        let mut ii = windows::Win32::UI::WindowsAndMessaging::ICONINFO::default();
        GetIconInfo(hicon, &mut ii).ok()?;

        // RAII：确保两个位图一定被释放，消除原来散落各处的重复 DeleteObject
        struct BmGuard(windows::Win32::Graphics::Gdi::HBITMAP);
        impl Drop for BmGuard {
            fn drop(&mut self) {
                if !self.0 .0.is_null() {
                    unsafe { let _ = DeleteObject(HGDIOBJ(self.0 .0)); }
                }
            }
        }
        let _color_guard = BmGuard(ii.hbmColor);
        let _mask_guard = BmGuard(ii.hbmMask);

        // 优先用彩色位图
        if !ii.hbmColor.0.is_null() {
            return bitmap_to_rgba(ii.hbmColor);
        }
        // 退化路径：只有 mask 的单色图标（部分系统图标），
        // 用 AND/XOR 双平面合成一张 32 位图，避免直接丢掉图标
        if ii.hbmMask.0.is_null() {
            return None;
        }
        let (w, h) = {
            let mut bm = BITMAP::default();
            if GetObjectW(
                HGDIOBJ(ii.hbmMask.0),
                std::mem::size_of::<BITMAP>() as i32,
                Some(&mut bm as *mut _ as *mut _),
            ) == 0
            {
                return None;
            }
            // mask 高度是实际图标高的 2 倍（AND 在上，XOR 在下）
            (bm.bmWidth, bm.bmHeight / 2)
        };
        if w <= 0 || h <= 0 {
            return None;
        }
        let (wu, hu) = (w as u32, h as u32);
        let mut buf = vec![0u8; (wu as usize) * (hu as usize) * 4];
        let dc = CreateCompatibleDC(None);
        if dc.0.is_null() {
            return None;
        }
        let mut bi = BITMAPINFO::default();
        bi.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        };
        // 取下半部分 XOR 单色图
        let lines = GetDIBits(
            dc,
            ii.hbmMask,
            0,
            hu,
            Some(buf.as_mut_ptr() as *mut _),
            &mut bi,
            DIB_RGB_COLORS,
        );
        let _ = DeleteDC(dc);
        if lines == 0 {
            return None;
        }
        // 单色图：非黑像素视为前景，转白字
        for px in buf.chunks_exact_mut(4) {
            let lum = (px[0] as u16 + px[1] as u16 + px[2] as u16) / 3;
            let v = if lum > 127 { 240u8 } else { 0u8 };
            px[0] = v;
            px[1] = v;
            px[2] = v;
            px[3] = if v > 0 { 255 } else { 0 };
        }
        Some((wu, hu, buf))
    }
}

fn load_icon_for(path: &Path) -> Option<(u32, u32, Vec<u8>)> {
    unsafe {
        let wpath = to_wide(path.as_os_str());
        let mut info = SHFILEINFOW::default();
        let r = SHGetFileInfoW(
            PCWSTR(wpath.as_ptr()),
            // dwFileAttributes：SHGFI_ICON 时被忽略，按 MSDN 惯例传 0
            FILE_FLAGS_AND_ATTRIBUTES(0),
            Some(&mut info),
            std::mem::size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_LARGEICON,
        );
        if r == 0 || info.hIcon.0.is_null() {
            return None;
        }
        let rgba = hicon_to_rgba(info.hIcon);
        let _ = DestroyIcon(info.hIcon);
        rgba
    }
}

// ---------- lnk 解析 ----------

fn resolve_lnk(lnk: &Path) -> Option<PathBuf> {
    unsafe {
        let link: IShellLinkW =
            CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let pf: IPersistFile = link.cast().ok()?;
        let wpath = to_wide(lnk.as_os_str());
        pf.Load(PCWSTR(wpath.as_ptr()), STGM_READ).ok()?;

        // [FIX] 传入真实缓冲区长度，避免长路径被截断
        const MAX: usize = 4096;
        let mut buf = vec![0u16; MAX];
        link.GetPath(&mut buf, std::ptr::null_mut(), 0).ok()?;
        let len = buf.iter().position(|&c| c == 0).unwrap_or(0);
        if len == 0 {
            return None;
        }
        let s = String::from_utf16_lossy(&buf[..len]);
        if s.trim().is_empty() {
            return None;
        }
        Some(PathBuf::from(s))
    }
}

// ---------- 扫描 ----------

/// 后台扫描结果（Send：只含纯数据，不含 TextureHandle / Context）。
/// 把"目录状态"和"条目"分开表达，避免用裸 bool 猜语义。
struct ScanResult {
    dir: PathBuf,
    apps: Vec<ScannedApp>,
    /// 目录本次是否由程序新建（首次运行）
    newly_created: bool,
    /// 目录是否可访问（false 时 apps 一定为空，UI 需要报错而不是显示"空文件夹"）
    accessible: bool,
    /// 出错时的说明文字
    io_error: Option<String>,
}

/// 后台扫描出的纯数据条目；图标由 UI 线程后续懒加载填入
struct ScannedApp {
    name: String,
    name_lower: String,
    path: PathBuf,
    target: PathBuf,
    is_lnk: bool,
}

/// 图标加载任务：UI 线程投递，图标 worker 顺序处理
struct IconJob {
    key: String,
    path: PathBuf,
}

/// 后台线程：只做目录遍历与 .lnk 解析，不碰 GDI / egui Context
fn scan_apps_light() -> ScanResult {
    // .lnk 解析走 COM，子线程必须自行初始化（RAII 自动配对 CoUninitialize）
    let _com = ComGuard::init();
    let base = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let dir = base.join("apps");

    // [FIX] 目录不存在 -> 自动创建，而不是静默返回空列表让用户对着白屏发呆
    let existed = dir.exists();
    let mut newly_created = false;
    if !existed {
        match std::fs::create_dir_all(&dir) {
            Ok(()) => newly_created = true,
            Err(e) => {
                let msg = format!("{}", e);
                eprintln!("无法创建 apps 目录 {:?}: {}", dir, msg);
                return ScanResult {
                    dir,
                    apps: Vec::new(),
                    newly_created: false,
                    accessible: false,
                    io_error: Some(format!("无法创建目录：{}", msg)),
                };
            }
        }
    }

    let mut out = Vec::new();
    let rd = match std::fs::read_dir(&dir) {
        Ok(r) => r,
        Err(e) => {
            let msg = format!("{}", e);
            eprintln!("无法读取 apps 目录 {:?}: {}", dir, msg);
            return ScanResult {
                dir,
                apps: Vec::new(),
                newly_created,
                accessible: false,
                io_error: Some(format!("无法读取目录：{}", msg)),
            };
        }
    };

    for e in rd.flatten() {
        let p = e.path();
        if !p.is_file() {
            continue;
        }
        let ext = p
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_lowercase();
        if ext != "exe" && ext != "lnk" {
            continue;
        }
        let name = p
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        if name.is_empty() {
            continue;
        }
        let is_lnk = ext == "lnk";
        let target = if is_lnk {
            resolve_lnk(&p).unwrap_or_else(|| p.clone())
        } else {
            p.clone()
        };

        out.push(ScannedApp {
            name_lower: name.to_lowercase(),
            name,
            path: p,
            target,
            is_lnk,
        });
    }
    out.sort_by(|a, b| a.name_lower.cmp(&b.name_lower));
    ScanResult {
        dir,
        apps: out,
        newly_created,
        accessible: true,
        io_error: None,
    }
}

/// 图标 worker 的循环体：顺序消费任务，GDI 解析是重活，放进线程。
/// 每完成一个就写入缓存并 request_repaint 通知 UI 更新。
fn icon_worker_loop(
    rx: mpsc::Receiver<IconJob>,
    ctx: egui::Context,
    cache: IconCache,
) {
    // COM 初始化：SHGetFileInfoW /图标解析需要；多线程各自初始化
    let _com = ComGuard::init();
    while let Ok(job) = rx.recv() {
        // 命中缓存就不重复 GDI 解析
        let cached = {
            cache.lock().ok().and_then(|g| g.get(&job.key).cloned())
        };
        if cached.is_none() {
            let fresh = load_icon_for(&job.path).map(|(w, h, rgba)| {
                Arc::new(egui::ColorImage::from_rgba_unmultiplied(
                    [w as usize, h as usize],
                    &rgba,
                ))
            });
            if let Ok(mut g) = cache.lock() {
                g.insert(job.key, fresh);
            }
        }
        ctx.request_repaint();
    }
}

// ---------- 启动 ----------

/// 返回 Ok(()) 或 Err(错误码)
fn launch_silent(target: &Path, as_admin: bool) -> Result<(), i32> {
    unsafe {
        let wpath = to_wide(target.as_os_str());
        let verb_w: Vec<u16> = if as_admin {
            "runas\0".encode_utf16().collect()
        } else {
            "open\0".encode_utf16().collect()
        };
        let r = ShellExecuteW(
            None,
            PCWSTR(verb_w.as_ptr()),
            PCWSTR(wpath.as_ptr()),
            None,
            None,
            SW_SHOWNORMAL,
        );
        let code = r.0 as isize;
        if code <= 32 {
            Err(code as i32)
        } else {
            Ok(())
        }
    }
}

fn reveal_in_explorer(path: &Path) -> Result<(), i32> {
    unsafe {
        // explorer /select,"路径"
        let arg = format!("/select,\"{}\"", path.to_string_lossy());
        let arg_w: Vec<u16> = arg.encode_utf16().chain(std::iter::once(0)).collect();
        let verb_w: Vec<u16> = "open\0".encode_utf16().collect();
        let exe_w: Vec<u16> = "explorer.exe\0".encode_utf16().collect();
        let r = ShellExecuteW(
            None,
            PCWSTR(verb_w.as_ptr()),
            PCWSTR(exe_w.as_ptr()),
            PCWSTR(arg_w.as_ptr()),
            None,
            SW_SHOWNORMAL,
        );
        let code = r.0 as isize;
        if code <= 32 { Err(code as i32) } else { Ok(()) }
    }
}

/// ShellExecute 常见错误码 -> 人话
fn describe_error(code: i32, as_admin: bool) -> String {
    let base = match code {
        2 => "系统找不到指定的文件。",
        3 => "系统找不到指定的路径。",
        5 => "拒绝访问（权限不足）。",
        8 => "内存不足。",
        31 => "没有与此文件类型关联的应用程序。",
        1155 => "没有与此文件类型关联的应用程序。",
        1223 => "操作已被用户取消（UAC 弹窗被拒绝）。",
        _ => "未知错误。",
    };
    let hint = if as_admin {
        "可能原因：UAC 被取消，或目标不允许提权。"
    } else {
        "可能原因：目标需要管理员权限，或被安全软件拦截。\n可以试试右键 →「以管理员身份运行」。"
    };
    format!("启动失败（错误码 {}）\n\n{}\n\n{}", code, base, hint)
}

// ---------- App ----------

struct MyApp {
    apps_dir: PathBuf,
    apps: Vec<AppEntry>,
    filtered: Vec<usize>,
    search: String,
    last_query: String, // 搜索词缓存，未变化则不重算
    view: ViewMode,
    selected: Option<usize>, // 键盘选中的索引（apps 下标）
    error: Option<String>,
    icon_cache: IconCache,
    icon_tx: mpsc::Sender<IconJob>,
    requested_icons: HashSet<String>, // 已投递过图标任务的 key，避免重复
    scan_rx: mpsc::Receiver<ScanResult>,
    scan_tx: mpsc::Sender<ScanResult>,
    scanning: bool,        // 首次/重新扫描中 -> 显示加载提示
    accessible: bool,      // apps 目录是否可访问
    newly_created: bool,   // 目录是本次新建的 -> 显示引导
    io_error: Option<String>,
    cols: usize,           // 网格当前列数（每帧回写，供键盘导航）
    scroll_to_selected: bool, // 选区跳转后本帧滚动到选中项，避免每帧强拉回
    font_pending: bool,    // 窗口出现后再延迟加载 CJK 字体（避免拖慢启动）
    show_about: bool,      // “关于”弹窗开关
}

impl MyApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        // 字体不在 new 里加载：CJK 字体文件较大，同步读取会拖慢窗口首次显示。
        // 改到主窗口出现后的第一帧 update 里再加载。
        let ctx = cc.egui_ctx.clone();

        let icon_cache: IconCache = Arc::new(Mutex::new(HashMap::new()));

        // 图标 worker：后台顺序解析图标，每完成一个通知 UI 重绘
        let (icon_tx, icon_rx) = mpsc::channel::<IconJob>();
        let icon_ctx = ctx.clone();
        let icon_cache_worker = icon_cache.clone();
        std::thread::Builder::new()
            .name("qibox-icon-worker".into())
            .spawn(move || icon_worker_loop(icon_rx, icon_ctx, icon_cache_worker))
            .expect("spawn icon worker failed");

        // 扫描通道：后台扫描完成后把纯数据送回 UI 线程
        let (scan_tx, scan_rx) = mpsc::channel::<ScanResult>();
        let scan_ctx = ctx.clone();
        let scan_tx_bg = scan_tx.clone();
        std::thread::Builder::new()
            .name("qibox-scanner".into())
            .spawn(move || {
                let r = scan_apps_light();
                let _ = scan_tx_bg.send(r);
                scan_ctx.request_repaint();
            })
            .expect("spawn scanner failed");

        // new 阶段不扫描：窗口先显示，apps 为空，等后台结果
        Self {
            apps_dir: PathBuf::new(),
            apps: Vec::new(),
            filtered: Vec::new(),
            search: String::new(),
            last_query: String::new(),
            view: ViewMode::Grid,
            selected: None,
            error: None,
            icon_cache,
            icon_tx,
            requested_icons: HashSet::new(),
            scan_rx,
            scan_tx,
            scanning: true,
            accessible: true,
            newly_created: false,
            io_error: None,
            cols: 4,
            scroll_to_selected: false,
            font_pending: true,
            show_about: false,
        }
    }

    /// 发起后台扫描；结果由 update() 的 try_recv 消费
    fn rescan(&mut self, _ctx: &egui::Context) {
        if self.scanning {
            return; // 已有扫描在跑，避免重复线程
        }
        self.scanning = true;
        let ctx = _ctx.clone();
        let tx = self.scan_tx.clone();
        std::thread::Builder::new()
            .name("qibox-scanner".into())
            .spawn(move || {
                let r = scan_apps_light();
                let _ = tx.send(r);
                ctx.request_repaint();
            })
            .expect("spawn scanner failed");
    }

    /// 应用后台扫描结果（只在 UI 线程调用）
    fn apply_scan_result(&mut self, r: ScanResult) {
        self.apps_dir = r.dir;
        self.apps = r.apps
            .into_iter()
            .map(|s| AppEntry {
                name_lower: s.name_lower,
                name: s.name,
                path: s.path,
                target: s.target,
                is_lnk: s.is_lnk,
                icon: None,
            })
            .collect();
        self.accessible = r.accessible;
        self.newly_created = r.newly_created;
        self.io_error = r.io_error.clone();
        if let Some(e) = r.io_error {
            self.error = Some(e);
        }
        self.scanning = false;
        self.requested_icons.clear(); // 重新扫描后允许对同名路径重新投递图标
        self.refresh_filter(true); // 强制重算过滤
        self.select_first();
    }

    /// 批量投递图标任务；key 去重由 requested_icons 保证。
    fn request_icons(&mut self, jobs: Vec<IconJob>) {
        for job in jobs {
            if self.requested_icons.contains(&job.key) {
                continue;
            }
            self.requested_icons.insert(job.key.clone());
            let _ = self.icon_tx.send(job);
        }
    }

    /// 为条目构造图标任务（渲染循环里只读调用，稍后统一投递）
    fn icon_job_for(app: &AppEntry) -> Option<IconJob> {
        if app.icon.is_some() {
            return None;
        }
        Some(IconJob {
            key: app.path.to_string_lossy().to_string(),
            path: app.path.clone(),
        })
    }

    /// 每帧消费扫描结果；把已解析好的图标缓存转成纹理填入条目。
    fn poll_background(&mut self, ctx: &egui::Context) {
        // 扫描结果（try_recv 非阻塞）
        while let Ok(r) = self.scan_rx.try_recv() {
            self.apply_scan_result(r);
        }

        // 图标：缓存里已解析好的 -> 建纹理。全部加载完后每帧零开销。
        if !self.apps.iter().any(|a| a.icon.is_none()) {
            return;
        }
        let guard = match self.icon_cache.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        // 收集待建纹理的 key -> image 快照，随后释放锁再去建纹理
        let mut ready: HashMap<String, Arc<egui::ColorImage>> = HashMap::new();
        for app in &self.apps {
            if app.icon.is_some() {
                continue;
            }
            let key = app.path.to_string_lossy().to_string();
            if let Some(Some(image)) = guard.get(&key) {
                ready.insert(key, image.clone());
            }
        }
        drop(guard);
        for app in &mut self.apps {
            if app.icon.is_some() {
                continue;
            }
            let key = app.path.to_string_lossy().to_string();
            if let Some(image) = ready.get(&key) {
                let handle = ctx.load_texture(
                    format!("icon_{}", key),
                    (**image).clone(),
                    egui::TextureOptions::LINEAR,
                );
                app.icon = Some(handle);
            }
        }
    }

    fn refresh_filter(&mut self, force: bool) {
        let q = self.search.trim().to_lowercase();
        // 纯空白视为空：搜索框内容为空时自动清空搜索词
        if q.is_empty() && !self.search.is_empty() {
            self.search.clear();
        }
        if !force && q == self.last_query {
            return; // [PERF] 搜索词没变就不重算
        }
        self.last_query = q.clone();
        self.filtered = self
            .apps
            .iter()
            .enumerate()
            .filter(|(_, a)| q.is_empty() || a.name_lower.contains(&q))
            .map(|(i, _)| i)
            .collect();
        // 选区兜底：原选中项被过滤掉则回到第一项
        let valid = self
            .selected
            .map(|s| self.filtered.contains(&s))
            .unwrap_or(false);
        if !valid {
            self.selected = self.filtered.first().copied();
            self.scroll_to_selected = true;
        }
    }

    /// 二维移动：dx 为左右列偏移，dy 为上下行偏移。
    /// 网格模式下 dy 会按真实列数换算，列表模式只看 dy。
    fn move_selection(&mut self, dx: isize, dy: isize) {
        if self.filtered.is_empty() {
            return;
        }
        let cur = self
            .selected
            .and_then(|s| self.filtered.iter().position(|&x| x == s))
            .unwrap_or(0) as isize;
        let len = self.filtered.len() as isize;

        let step = match self.view {
            ViewMode::List => dy,
            ViewMode::Grid => {
                let cols = self.cols.max(1) as isize;
                dy * cols + dx
            }
        };
        if step == 0 {
            return;
        }
        let next = (cur + step).clamp(0, len - 1);
        self.selected = Some(self.filtered[next as usize]);
    }

    fn select_first(&mut self) {
        self.selected = self.filtered.first().copied();
        self.scroll_to_selected = true;
    }

    fn launch_selected(&mut self) {
        if let Some(idx) = self.selected {
            self.do_launch(idx, false);
        }
    }

    fn do_launch(&mut self, idx: usize, as_admin: bool) {
        let target = self.apps[idx].target.clone();
        if let Err(code) = launch_silent(&target, as_admin) {
            self.error = Some(describe_error(code, as_admin));
        }
    }
}

impl eframe::App for MyApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // 主窗口已经显示，此时才加载 CJK 字体，避免拖慢首次绘制
        if self.font_pending {
            self.font_pending = false;
            install_cjk_font(ctx);
        }

        // 消费来自空态/右键菜单的刷新请求（借用不到 &mut self 的地方用它）
        let rescan_req = ctx.memory(|m| m.data.get_temp::<bool>(rescan_flag()) == Some(true));
        if rescan_req {
            ctx.memory_mut(|m| m.data.remove::<bool>(rescan_flag()));
            self.rescan(ctx);
        }

        // 非阻塞消费后台结果：扫描数据 + 图标纹理（worker 完成时会 request_repaint）
        self.poll_background(ctx);

        self.refresh_filter(false);

        // ---- 全局键盘导航 ----
        // 搜索框聚焦时：↑↓ 移动选区、Enter 启动
        // 搜索框未聚焦时：同样生效（除非用户正在别的输入框里打字）
        let search_focused = ctx.memory(|m| m.has_focus(search_id()));
        let typing_elsewhere = ctx.wants_keyboard_input() && !search_focused;

        if !typing_elsewhere {
            let mut dx = 0isize;
            let mut dy = 0isize;
            let mut enter = false;
            ctx.input(|i| {
                if i.key_pressed(egui::Key::ArrowDown) {
                    dy += 1;
                }
                if i.key_pressed(egui::Key::ArrowUp) {
                    dy -= 1;
                }
                if i.key_pressed(egui::Key::ArrowRight) {
                    dx += 1;
                }
                if i.key_pressed(egui::Key::ArrowLeft) {
                    dx -= 1;
                }
                if i.key_pressed(egui::Key::Enter) {
                    enter = true;
                }
            });
            if dx != 0 || dy != 0 {
                self.move_selection(dx, dy);
                self.scroll_to_selected = true;
            }
            if enter {
                self.launch_selected();
            }
            if ctx.input(|i| i.key_pressed(egui::Key::F5)) {
                self.rescan(ctx);
            }
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            // ---- 顶部工具栏：全部原生控件 ----
            ui.horizontal(|ui| {
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut self.search)
                        .id(search_id())
                        .hint_text("搜索应用…  (↑↓ 选择, Enter 启动, F5 刷新)")
                        .desired_width(ui.available_width() - 225.0),
                );
                if resp.changed() {
                    // 搜索词变化（包括清空）都会立即重算过滤
                    self.refresh_filter(false);
                    self.select_first();
                }
                if ui.button("↻ 刷新").clicked() {
                    self.rescan(ctx);
                }
                let grid = ui.selectable_label(self.view == ViewMode::Grid, "▦ 网格");
                if grid.clicked() {
                    self.view = ViewMode::Grid;
                }
                let list = ui.selectable_label(self.view == ViewMode::List, "☰ 列表");
                if list.clicked() {
                    self.view = ViewMode::List;
                }
                if ui.button("ⓘ 关于").clicked() {
                    self.show_about = true;
                }
            });
            ui.separator();

            // ---- 状态提示 ----
            if !self.accessible {
                ui.horizontal(|ui| {
                    ui.colored_label(
                        egui::Color32::from_rgb(255, 150, 90),
                        "⚠ 无法访问 apps 目录：",
                    );
                    ui.monospace(self.apps_dir.to_string_lossy());
                });
                if let Some(e) = &self.io_error {
                    ui.label(egui::RichText::new(e).weak().small());
                }
                ui.add_space(6.0);
                if ui.button("↻ 重试").clicked() {
                    self.rescan(ctx);
                }
                return;
            }

            if self.scanning {
                ui.vertical_centered(|ui| {
                    ui.add_space(60.0);
                    ui.spinner();
                    ui.add_space(8.0);
                    ui.label(egui::RichText::new("正在扫描应用…").weak());
                });
                return;
            }

            if self.apps.is_empty() {
                let newly = self.newly_created;
                self.show_empty_hint(ui, newly);
                return;
            }

            ui.horizontal(|ui| {
                if self.search.trim().is_empty() {
                    ui.label(format!("共 {} 个应用", self.apps.len()));
                } else {
                    ui.label(format!(
                        "匹配 {} / {} 个应用",
                        self.filtered.len(),
                        self.apps.len()
                    ));
                    if ui.small_button("清除搜索").clicked() {
                        self.search.clear();
                        self.refresh_filter(false);
                        self.select_first();
                    }
                }
            });
            ui.add_space(4.0);

            // ---- 内容区（可滚动）----
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    match self.view {
                        ViewMode::Grid => self.show_grid(ui),
                        ViewMode::List => self.show_list(ui),
                    }
                });
        });

        // ---- 错误弹窗：非阻塞，用原生 Window ----
        if self.error.is_some() {
            let mut open = true;
            let mut close = false;
            egui::Window::new("提示")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .open(&mut open)
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.colored_label(egui::Color32::from_rgb(255, 120, 120), "✕");
                        ui.label(self.error.as_deref().unwrap_or(""));
                    });
                    ui.add_space(8.0);
                    ui.vertical_centered_justified(|ui| {
                        if ui.button("知道了").clicked() {
                            close = true;
                        }
                    });
                });
            if !open || close {
                self.error = None;
            }
        }

        // ---- 关于弹窗 ----
        if self.show_about {
            let mut open = true;
            let mut close = false;
            egui::Window::new("关于 QiBox")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .open(&mut open)
                .show(ctx, |ui| {
                    ui.vertical_centered(|ui| {
                        ui.add_space(6.0);
                        ui.heading("QiBox");
                        ui.label(egui::RichText::new(format!("版本 {}", env!("CARGO_PKG_VERSION"))).weak());
                        ui.add_space(4.0);
                        ui.label("轻量级 Windows 应用启动器");
                    });
                    ui.separator();
                    ui.label("把常用程序和快捷方式放进 apps 目录，用网格或列表快速查找并一键启动。");
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.label("开源地址：");
                        ui.hyperlink("https://github.com/0x6768/qibox");
                    });
                    ui.add_space(8.0);
                    ui.vertical_centered_justified(|ui| {
                        if ui.button("关闭").clicked() {
                            close = true;
                        }
                    });
                });
            if !open || close {
                self.show_about = false;
            }
        }
    }
}

impl MyApp {
    fn apply_actions(
        &mut self,
        activate: Option<usize>,
        admin: Option<usize>,
        reveal: Option<usize>,
    ) {
        if let Some(i) = activate {
            self.selected = Some(i);
            self.do_launch(i, false);
        }
        if let Some(i) = admin {
            self.selected = Some(i);
            self.do_launch(i, true);
        }
        if let Some(i) = reveal {
            if let Err(code) = reveal_in_explorer(&self.apps[i].path) {
                self.error = Some(format!("打开文件夹失败（错误码 {}）", code));
            }
        }
    }

    fn show_empty_hint(&self, ui: &mut egui::Ui, newly_created: bool) {
        ui.add_space(20.0);
        ui.vertical_centered(|ui| {
            ui.label(egui::RichText::new("📂").size(40.0));
            ui.add_space(8.0);
            if newly_created {
                ui.heading("已为你创建 apps 目录");
            } else {
                ui.heading("apps 目录里还没有应用");
            }
            ui.add_space(6.0);
            ui.label("把常用的 .exe 或快捷方式（.lnk）放进下面这个文件夹，就能在这里一键启动：");
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let path = self.apps_dir.to_string_lossy().to_string();
                ui.monospace(&path);
                if ui.small_button("复制路径").clicked() {
                    copy_to_clipboard(ui.ctx(), &path);
                }
                if ui.small_button("打开文件夹").clicked() {
                    // 目录本身用 open 即可，失败只记录不弹窗
                    let _ = reveal_in_explorer(&self.apps_dir);
                }
            });
            ui.add_space(10.0);
            if ui.button("↻ 重新扫描").clicked() {
                // 借助 ctx 触发：把请求放到下帧处理
                ui.ctx().memory_mut(|m| {
                    m.data.insert_temp(rescan_flag(), true)
                });
            }
            ui.add_space(12.0);
            ui.label(
                egui::RichText::new(
                    "提示：右键条目可「以管理员身份运行」或「打开文件位置」 · ↑↓ 选择 · Enter 启动 · F5 刷新",
                )
                .weak(),
            );
        });
    }

    /// 条目右键菜单（原生 Ui::menu / ctx_menu 风格）
    /// 右键菜单。只接收条目快照，不碰 &self，避免与 &mut self 的绘制方法冲突。
    fn entry_context_menu(
        resp: &egui::Response,
        name: &str,
        is_lnk: bool,
        target: &Path,
        idx: usize,
        activate: &mut Option<usize>,
        admin: &mut Option<usize>,
        reveal: &mut Option<usize>,
    ) {
        let mut req_rescan = false;
        resp.context_menu(|ui| {
            ui.label(egui::RichText::new(name).strong());
            if is_lnk {
                ui.label(
                    egui::RichText::new(format!("→ {}", target.to_string_lossy()))
                        .weak()
                        .small(),
                );
            } else {
                ui.label(egui::RichText::new("可执行文件").weak().small());
            }
            ui.separator();
            if ui.button("▶  打开").clicked() {
                *activate = Some(idx);
                ui.close();
            }
            if ui.button("🛡  以管理员身份运行").clicked() {
                *admin = Some(idx);
                ui.close();
            }
            ui.separator();
            if ui.button("📁  打开文件位置").clicked() {
                *reveal = Some(idx);
                ui.close();
            }
            if ui.button("🔄  刷新列表").clicked() {
                req_rescan = true;
                ui.close();
            }
        });
        if req_rescan {
            resp.ctx.memory_mut(|m| m.data.insert_temp(rescan_flag(), true));
        }
    }

    /// 网格渲染。纯函数式：只读快照 + 纹理，不持有 &self，
    /// 这样调用方可以在同一作用域里继续 &mut self 处理动作。
    #[allow(clippy::too_many_arguments)]
    fn show_grid(&mut self, ui: &mut egui::Ui) {
        let cols = ((ui.available_width() / 132.0).floor() as usize).clamp(1, 8);
        self.cols = cols;
        let need_scroll = self.scroll_to_selected;
        self.scroll_to_selected = false;

        let mut activate = None;
        let mut admin = None;
        let mut reveal = None;

        let n = self.filtered.len();
        let mut icon_jobs: Vec<IconJob> = Vec::new();
        let clip = ui.clip_rect();
        egui::Grid::new("apps_grid")
            .num_columns(cols)
            .spacing([10.0, 10.0])
            .show(ui, |ui| {
            for (pos, &idx) in self.filtered.iter().enumerate() {
                let app = &self.apps[idx];
                let is_sel = self.selected == Some(idx);

                // 原生 Button：自带 hover / press / focus 反馈
                let btn = egui::Button::new(egui::RichText::new("").size(1.0))
                    .min_size(egui::vec2(112.0, 96.0))
                    .selected(is_sel);

                let resp = ui
                    .allocate_ui_with_layout(
                        egui::vec2(116.0, 104.0),
                        egui::Layout::top_down(egui::Align::Center),
                        |ui| {
                            let r = ui.add(btn);
                            // 图标和文字画在按钮之上（child UI 不拦截输入，点击仍归按钮）
                            let mut child = ui.new_child(
                                egui::UiBuilder::new()
                                    .max_rect(r.rect.shrink(6.0))
                                    .layout(egui::Layout::top_down(egui::Align::Center)),
                            );
                            child.add_space(4.0);
                            match &app.icon {
                                Some(t) => {
                                    child.add(
                                        egui::Image::new(t)
                                            .fit_to_exact_size(egui::vec2(44.0, 44.0)),
                                    );
                                }
                                None => {
                                    child.label(egui::RichText::new("📄").size(40.0));
                                }
                            }
                            child.add_space(2.0);
                            child.label(
                                egui::RichText::new(truncate(&app.name, 12))
                                    .size(12.0)
                                    .strong(),
                            );
                            r
                        },
                    )
                    .inner;

                // 懒加载：仅对进入可视区域的条目请求图标
                if resp.rect.intersects(clip) {
                    if let Some(job) = Self::icon_job_for(app) {
                        icon_jobs.push(job);
                    }
                }

                if resp.clicked() || resp.double_clicked() {
                    activate = Some(idx);
                }
                let target = self.apps[idx].target.clone();
                Self::entry_context_menu(
                    &resp, &app.name, app.is_lnk, &target, idx, &mut activate, &mut admin,
                    &mut reveal,
                );
                if is_sel && need_scroll {
                    resp.scroll_to_me(Some(egui::Align::Center));
                }

                if (pos + 1) % cols == 0 && pos + 1 < n {
                    ui.end_row();
                }
            }
            });

        self.request_icons(icon_jobs);
        self.apply_actions(activate, admin, reveal);
    }

    fn show_list(&mut self, ui: &mut egui::Ui) {
        let need_scroll = self.scroll_to_selected;
        self.scroll_to_selected = false;
        let mut activate = None;
        let mut admin = None;
        let mut reveal = None;
        let mut icon_jobs: Vec<IconJob> = Vec::new();
        let clip = ui.clip_rect();

        for &idx in &self.filtered {
            let app = &self.apps[idx];
            let is_sel = self.selected == Some(idx);

            let resp = ui
                .scope(|ui| {
                    let btn = egui::Button::new("")
                        .selected(is_sel)
                        .min_size(egui::vec2(ui.available_width(), 34.0));
                    let r = ui.add(btn);
                    let mut child = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(r.rect.shrink2(egui::vec2(8.0, 2.0)))
                            .layout(egui::Layout::left_to_right(egui::Align::Center)),
                    );
                    match &app.icon {
                        Some(t) => {
                            child.add(
                                egui::Image::new(t)
                                    .fit_to_exact_size(egui::vec2(22.0, 22.0)),
                            );
                        }
                        None => {
                            child.label("📄");
                        }
                    }
                    child.add_space(6.0);
                    child.label(egui::RichText::new(&app.name).strong());
                    let tip = if app.is_lnk {
                        app.target.to_string_lossy().into_owned()
                    } else {
                        app.path.to_string_lossy().into_owned()
                    };
                    child.with_layout(
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| {
                            ui.weak(egui::RichText::new(truncate(&tip, 48)).small());
                        },
                    );
                    r
                })
                .inner;

            // 懒加载：仅对进入可视区域的条目请求图标
            if resp.rect.intersects(clip) {
                if let Some(job) = Self::icon_job_for(app) {
                    icon_jobs.push(job);
                }
            }

            if resp.clicked() {
                activate = Some(idx);
            }
            let target = self.apps[idx].target.clone();
            Self::entry_context_menu(
                &resp, &app.name, app.is_lnk, &target, idx, &mut activate, &mut admin,
                &mut reveal,
            );
            if is_sel && need_scroll {
                resp.scroll_to_me(Some(egui::Align::Center));
            }
        }

        self.request_icons(icon_jobs);
        self.apply_actions(activate, admin, reveal);
    }
}
fn truncate(s: &str, max_chars: usize) -> String {
    let v: Vec<char> = s.chars().collect();
    if v.len() <= max_chars {
        s.to_string()
    } else {
        format!("{}…", v[..max_chars.saturating_sub(1)].iter().collect::<String>())
    }
}

fn copy_to_clipboard(ctx: &egui::Context, text: &str) {
    ctx.copy_text(text.to_string());
}

// ---------- 字体 ----------

fn install_cjk_font(ctx: &egui::Context) {
    // 微软雅黑优先（观感最好），依次回退
    const CANDIDATES: &[&str] = &[
        "C:\\Windows\\Fonts\\msyh.ttc",
        "C:\\Windows\\Fonts\\msyhl.ttc",
        "C:\\Windows\\Fonts\\simhei.ttf",
        "C:\\Windows\\Fonts\\simsun.ttc",
    ];
    for path in CANDIDATES {
        if let Ok(data) = std::fs::read(path) {
            let mut fonts = egui::FontDefinitions::default();
            fonts.font_data.insert(
                "cjk".into(),
                std::sync::Arc::new(egui::FontData::from_owned(data)),
            );
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, "cjk".into());
            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .insert(0, "cjk".into());
            ctx.set_fonts(fonts);
            return;
        }
    }
    eprintln!("警告：未找到中文字体，中文可能显示为方块");
}

// ---------- main ----------

fn main() -> eframe::Result<()> {
    let _com = ComGuard::init(); // [FIX] RAII 保证 CoUninitialize

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("QiBox")
            .with_inner_size([820.0, 580.0])
            .with_min_inner_size([520.0, 380.0]),
        ..Default::default()
    };
    eframe::run_native(
        "QiBox",
        options,
        Box::new(|cc| Ok(Box::new(MyApp::new(cc)))),
    )
}
