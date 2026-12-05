// tray_sidecar.cpp —— QiBox 托盘助手
//
// 职责：
//   1. 常驻系统托盘，不显示窗口；
//   2. 全局热键 Ctrl+Alt+Q：唤起 / 关闭 qibox；
//   3. 托盘右键菜单：打开/关闭、开机自启、退出；
//   4. 启动时校验同目录的 qibox.exe，缺失则报错退出。
//
// 行为说明：
//   - qibox 未被唤起的进程不会驻留（按第二次热键直接结束进程），
//     利用 Rust 冷启动快的特性把后台开销降到最低；
//   - qibox 已经运行且处于前台时，再按热键关闭它；
//   - qibox 已运行但不在前台时，按热键把它置前并置顶（TopMost）；
//   - 启动 qibox 时：先弹托盘气泡，再弹一个系统原生 Loading 窗口
//     （标准标题栏 + 一句 "Loading..."），主窗口出现后自动关闭；
//     5 秒超时兜底。

#define UNICODE
#define _UNICODE
#ifndef _WIN32_WINNT
#define _WIN32_WINNT 0x0600
#endif
#ifndef MOD_NOREPEAT
#define MOD_NOREPEAT 0x4000
#endif

#include <windows.h>
#include <shellapi.h>
#include <tlhelp32.h>
#include <cwchar>
#include <string>

// ---------------------------------------------------------------------------
// 常量
// ---------------------------------------------------------------------------

static const wchar_t kTargetExe[]  = L"qibox.exe";
static const wchar_t kMutexName[]  = L"QiBoxTraySidecar_SingleInstance";
static const wchar_t kRunKey[]     = L"Software\\Microsoft\\Windows\\CurrentVersion\\Run";
static const wchar_t kRunValue[]   = L"QiBoxTraySidecar";
static const wchar_t kClassName[]  = L"QiBoxTraySidecarWndClass";
static const wchar_t kLoadingClass[] = L"QiBoxLoadingWndClass";

static const UINT WM_TRAYICON = WM_APP + 1;
static const UINT HOTKEY_ID   = 1;
static const UINT ID_TOGGLE   = 1;
static const UINT ID_AUTOSTART = 2;
static const UINT ID_EXIT     = 3;

static const UINT IDT_LOADING_TIMEOUT = 1;
static const UINT kLoadingTimeoutMs   = 5000;

static HWND g_hwnd = nullptr;
static HWND g_loadingWnd = nullptr;
static NOTIFYICONDATAW g_nid = {};
static std::wstring g_targetPath;

// ---------------------------------------------------------------------------
// 工具
// ---------------------------------------------------------------------------

static std::wstring GetSelfPath() {
    wchar_t buf[MAX_PATH] = {0};
    DWORD n = GetModuleFileNameW(nullptr, buf, MAX_PATH);
    return std::wstring(buf, n);
}

static void ErrorBox(const std::wstring& msg) {
    MessageBoxW(nullptr, msg.c_str(), L"QiBox 托盘助手", MB_ICONERROR | MB_OK);
}

static DWORD FindPidByName(const wchar_t* name) {
    HANDLE snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
    if (snap == INVALID_HANDLE_VALUE) return 0;

    PROCESSENTRY32W pe = {};
    pe.dwSize = sizeof(pe);
    DWORD pid = 0;
    if (Process32FirstW(snap, &pe)) {
        do {
            if (_wcsicmp(pe.szExeFile, name) == 0) {
                pid = pe.th32ProcessID;
                break;
            }
        } while (Process32NextW(snap, &pe));
    }
    CloseHandle(snap);
    return pid;
}

struct FindWindowCtx {
    DWORD pid;
    HWND  hwnd;
};

static BOOL CALLBACK EnumWindowsProc(HWND h, LPARAM lParam) {
    FindWindowCtx* ctx = reinterpret_cast<FindWindowCtx*>(lParam);
    DWORD pid = 0;
    GetWindowThreadProcessId(h, &pid);
    if (pid == ctx->pid && IsWindowVisible(h)) {
        RECT rc = {};
        if (GetClientRect(h, &rc) && (rc.right > 0 || rc.bottom > 0)) {
            ctx->hwnd = h;
            return FALSE;
        }
    }
    return TRUE;
}

static HWND FindWindowByPid(DWORD pid) {
    FindWindowCtx ctx = {pid, nullptr};
    EnumWindows(EnumWindowsProc, reinterpret_cast<LPARAM>(&ctx));
    return ctx.hwnd;
}

static void BringToFront(HWND h) {
    if (!IsWindow(h)) return;

    if (IsIconic(h)) ShowWindow(h, SW_RESTORE);
    SetWindowPos(h, HWND_TOPMOST, 0, 0, 0, 0,
                 SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW);

    HWND fg = GetForegroundWindow();
    DWORD tidSelf = GetCurrentThreadId();
    DWORD tidFg = GetWindowThreadProcessId(fg, nullptr);
    bool attached = (tidFg != 0 && tidFg != tidSelf) &&
                    AttachThreadInput(tidSelf, tidFg, TRUE);
    SetForegroundWindow(h);
    BringWindowToTop(h);
    if (attached) AttachThreadInput(tidSelf, tidFg, FALSE);
    SetFocus(h);
}

// ---------------------------------------------------------------------------
// 托盘气泡
// ---------------------------------------------------------------------------

static void ShowTrayBalloon(const wchar_t* text) {
    g_nid.uFlags |= NIF_INFO;
    wcsncpy(g_nid.szInfoTitle, L"QiBox", 64);
    g_nid.szInfoTitle[63] = L'\0';
    wcsncpy(g_nid.szInfo, text, 256);
    g_nid.szInfo[255] = L'\0';
    g_nid.dwInfoFlags = NIIF_INFO;
    Shell_NotifyIconW(NIM_MODIFY, &g_nid);
}

// ---------------------------------------------------------------------------
// Loading 窗口（系统原生，只显示一句文字）
// ---------------------------------------------------------------------------

static LRESULT CALLBACK LoadingWndProc(HWND h, UINT msg, WPARAM wp, LPARAM lp) {
    switch (msg) {
    case WM_CREATE: {
        // 居中显示的系统静态文本
        HWND text = CreateWindowExW(
            0, L"STATIC", L"Loading...",
            WS_CHILD | WS_VISIBLE | SS_CENTER,
            20, 30, 280, 24,
            h, nullptr, GetModuleHandleW(nullptr), nullptr);

        HFONT font = (HFONT)GetStockObject(DEFAULT_GUI_FONT);
        SendMessageW(text, WM_SETFONT, (WPARAM)font, TRUE);

        SetTimer(h, IDT_LOADING_TIMEOUT, kLoadingTimeoutMs, nullptr);
        return 0;
    }
    case WM_TIMER:
        if (wp == IDT_LOADING_TIMEOUT) {
            KillTimer(h, IDT_LOADING_TIMEOUT);
            DestroyWindow(h);   // 超时兜底
        }
        return 0;
    case WM_CLOSE:
        DestroyWindow(h);
        return 0;
    case WM_DESTROY:
        KillTimer(h, IDT_LOADING_TIMEOUT);
        g_loadingWnd = nullptr;
        return 0;
    }
    return DefWindowProcW(h, msg, wp, lp);
}

static void ShowLoading() {
    if (g_loadingWnd) return;   // 防连按

    static bool registered = false;
    if (!registered) {
        WNDCLASSW wc = {};
        wc.lpfnWndProc = LoadingWndProc;
        wc.hInstance = GetModuleHandleW(nullptr);
        wc.hCursor = LoadCursorW(nullptr, IDC_ARROW);
        wc.hbrBackground = (HBRUSH)(COLOR_BTNFACE + 1);   // 系统对话框背景色
        wc.lpszClassName = kLoadingClass;
        if (RegisterClassW(&wc)) registered = true;
    }

    const int w = 320, h = 110;
    const int sw = GetSystemMetrics(SM_CXSCREEN);
    const int sh = GetSystemMetrics(SM_CYSCREEN);

    // 标准窗口：标题栏 + 关闭按钮，无最大化/最小化、不可调大小
    g_loadingWnd = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
        kLoadingClass, L"QiBox",
        WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU,
        (sw - w) / 2, (sh - h) / 2, w, h,
        nullptr, nullptr, GetModuleHandleW(nullptr), nullptr);
    if (!g_loadingWnd) return;

    // 去掉最大化按钮（保留系统菜单和关闭）
    LONG_PTR style = GetWindowLongPtrW(g_loadingWnd, GWL_STYLE);
    style &= ~WS_MAXIMIZEBOX;
    SetWindowLongPtrW(g_loadingWnd, GWL_STYLE, style);

    ShowWindow(g_loadingWnd, SW_SHOW);
    UpdateWindow(g_loadingWnd);
}

static void HideLoading() {
    if (!g_loadingWnd) return;
    KillTimer(g_loadingWnd, IDT_LOADING_TIMEOUT);
    DestroyWindow(g_loadingWnd);
    g_loadingWnd = nullptr;
}

// ---------------------------------------------------------------------------
// 核心动作
// ---------------------------------------------------------------------------

static void LaunchTarget() {
    // 1. 托盘气泡（系统原生）
    // ShowTrayBalloon(L"Starting QiBox...");

    // 2. 原生 Loading 窗口
    ShowLoading();

    STARTUPINFOW si = {};
    si.cb = sizeof(si);
    PROCESS_INFORMATION pi = {};

    std::wstring cmd = L"\"" + g_targetPath + L"\"";
    BOOL ok = CreateProcessW(
        g_targetPath.c_str(), &cmd[0],
        nullptr, nullptr, FALSE, 0,
        nullptr, nullptr, &si, &pi);

    if (!ok) {
        HideLoading();
        ErrorBox(L"启动 qibox.exe 失败，错误码：" + std::to_wstring(GetLastError()));
        return;
    }
    CloseHandle(pi.hThread);

    HWND h = nullptr;
    for (int i = 0; i < 150 && !h; ++i) {
        Sleep(30);
        h = FindWindowByPid(pi.dwProcessId);
    }
    CloseHandle(pi.hProcess);

    HideLoading();

    if (h) BringToFront(h);
    else ErrorBox(L"qibox.exe 已启动，但未找到它的窗口。");
}

static void ToggleTarget() {
    DWORD pid = FindPidByName(kTargetExe);
    if (pid == 0) {
        LaunchTarget();
        return;
    }

    HWND h = FindWindowByPid(pid);
    if (h && GetForegroundWindow() == h) {
        HANDLE ph = OpenProcess(PROCESS_TERMINATE, FALSE, pid);
        if (ph) {
            TerminateProcess(ph, 0);
            CloseHandle(ph);
        }
        return;
    }

    if (!h) {
        for (int i = 0; i < 30 && !h; ++i) {
            Sleep(100);
            h = FindWindowByPid(pid);
        }
    }
    if (h) BringToFront(h);
    else ErrorBox(L"找到 qibox.exe 进程，但没有找到它的窗口。");
}

// ---------------------------------------------------------------------------
// 开机自启
// ---------------------------------------------------------------------------

static bool IsAutostartEnabled() {
    HKEY key = nullptr;
    if (RegOpenKeyExW(HKEY_CURRENT_USER, kRunKey, 0, KEY_READ, &key) != ERROR_SUCCESS)
        return false;

    wchar_t buf[1024] = {0};
    DWORD len = sizeof(buf);
    LONG r = RegQueryValueExW(key, kRunValue, nullptr, nullptr,
                              reinterpret_cast<BYTE*>(buf), &len);
    RegCloseKey(key);
    if (r != ERROR_SUCCESS) return false;

    std::wstring val(buf);
    std::wstring self = GetSelfPath();
    return val == self || val == (L"\"" + self + L"\"");
}

static void SetAutostart(bool enable) {
    HKEY key = nullptr;
    if (RegOpenKeyExW(HKEY_CURRENT_USER, kRunKey, 0, KEY_SET_VALUE, &key) != ERROR_SUCCESS) {
        ErrorBox(L"无法打开开机自启注册表项。");
        return;
    }
    if (enable) {
        std::wstring cmd = L"\"" + GetSelfPath() + L"\"";
        RegSetValueExW(key, kRunValue, 0, REG_SZ,
                       reinterpret_cast<const BYTE*>(cmd.c_str()),
                       static_cast<DWORD>((cmd.size() + 1) * sizeof(wchar_t)));
    } else {
        RegDeleteValueW(key, kRunValue);
    }
    RegCloseKey(key);
}

// ---------------------------------------------------------------------------
// 托盘
// ---------------------------------------------------------------------------

static void ShowTrayMenu() {
    HMENU menu = CreatePopupMenu();
    AppendMenuW(menu, MF_STRING, ID_TOGGLE, L"打开 / 关闭 QiBox (Ctrl+Alt+Q)");
    AppendMenuW(menu, IsAutostartEnabled() ? (MF_STRING | MF_CHECKED) : MF_STRING,
                ID_AUTOSTART, L"开机自启");
    AppendMenuW(menu, MF_SEPARATOR, 0, nullptr);
    AppendMenuW(menu, MF_STRING, ID_EXIT, L"退出托盘助手");

    POINT pt = {};
    GetCursorPos(&pt);
    SetForegroundWindow(g_hwnd);
    TrackPopupMenu(menu, TPM_LEFTALIGN | TPM_TOPALIGN, pt.x, pt.y, 0, g_hwnd, nullptr);
    PostMessageW(g_hwnd, WM_NULL, 0, 0);
    DestroyMenu(menu);
}

static void AddTrayIcon(HINSTANCE hInst) {
    g_nid.cbSize = sizeof(g_nid);
    g_nid.hWnd = g_hwnd;
    g_nid.uID = 1;
    g_nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    g_nid.uCallbackMessage = WM_TRAYICON;

    HICON icon = ExtractIconW(hInst, g_targetPath.c_str(), 0);
    if (!icon || icon == reinterpret_cast<HICON>(1))
        icon = LoadIcon(nullptr, IDI_APPLICATION);
    g_nid.hIcon = icon;

    wcsncpy(g_nid.szTip, L"QiBox 托盘助手  Ctrl+Alt+Q 唤起", 128);
    g_nid.szTip[127] = L'\0';
    Shell_NotifyIconW(NIM_ADD, &g_nid);

    ShowTrayBalloon(L"已驻留托盘，按 Ctrl+Alt+Q 唤起 QiBox。");
}

// ---------------------------------------------------------------------------
// 窗口过程
// ---------------------------------------------------------------------------

static LRESULT CALLBACK WndProc(HWND h, UINT msg, WPARAM wp, LPARAM lp) {
    switch (msg) {
    case WM_TRAYICON:
        if (lp == WM_RBUTTONUP) ShowTrayMenu();
        else if (lp == WM_LBUTTONDBLCLK) ToggleTarget();
        break;

    case WM_HOTKEY:
        if (wp == HOTKEY_ID) ToggleTarget();
        break;

    case WM_COMMAND:
        switch (LOWORD(wp)) {
        case ID_TOGGLE:    ToggleTarget(); break;
        case ID_AUTOSTART: SetAutostart(!IsAutostartEnabled()); break;
        case ID_EXIT:      PostQuitMessage(0); break;
        }
        break;

    case WM_DESTROY:
        HideLoading();
        Shell_NotifyIconW(NIM_DELETE, &g_nid);
        UnregisterHotKey(h, HOTKEY_ID);
        if (g_nid.hIcon) DestroyIcon(g_nid.hIcon);
        PostQuitMessage(0);
        break;

    default:
        return DefWindowProcW(h, msg, wp, lp);
    }
    return 0;
}

// ---------------------------------------------------------------------------
// 入口
// ---------------------------------------------------------------------------

int WINAPI WinMain(HINSTANCE hInst, HINSTANCE, LPSTR, int) {
    HANDLE mutex = CreateMutexW(nullptr, TRUE, kMutexName);
    if (mutex && GetLastError() == ERROR_ALREADY_EXISTS) {
        MessageBoxW(nullptr, L"QiBox 托盘助手已在运行。", L"QiBox", MB_ICONINFORMATION);
        CloseHandle(mutex);
        return 0;
    }

    std::wstring self = GetSelfPath();
    size_t slash = self.find_last_of(L"\\/");
    std::wstring dir = (slash == std::wstring::npos) ? L"" : self.substr(0, slash);
    g_targetPath = dir + L"\\" + kTargetExe;
    if (GetFileAttributesW(g_targetPath.c_str()) == INVALID_FILE_ATTRIBUTES) {
        ErrorBox(L"未找到 " + g_targetPath +
                 L"。\n请将 qibox.exe 放在与 tray_sidecar.exe 相同的目录下。");
        CloseHandle(mutex);
        return 1;
    }

    WNDCLASSW wc = {};
    wc.lpfnWndProc = WndProc;
    wc.hInstance = hInst;
    wc.lpszClassName = kClassName;
    if (!RegisterClassW(&wc)) {
        ErrorBox(L"注册窗口类失败。");
        CloseHandle(mutex);
        return 1;
    }
    g_hwnd = CreateWindowExW(0, kClassName, L"QiBoxTraySidecar", 0,
                             0, 0, 0, 0, nullptr, nullptr, hInst, nullptr);
    if (!g_hwnd) {
        ErrorBox(L"创建隐藏窗口失败。");
        CloseHandle(mutex);
        return 1;
    }

    if (!RegisterHotKey(g_hwnd, HOTKEY_ID, MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, 'Q')) {
        ErrorBox(L"注册热键 Ctrl+Alt+Q 失败，可能已被其他程序占用。");
        CloseHandle(mutex);
        return 1;
    }

    AddTrayIcon(hInst);

    MSG msg = {};
    while (GetMessageW(&msg, nullptr, 0, 0)) {
        TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }

    CloseHandle(mutex);
    return 0;
}