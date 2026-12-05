# QiBox

一个轻量级的 Windows 应用启动器。把常用的程序和快捷方式集中放到一个文件夹里，用网格或列表快速查找并一键启动。

基于 Rust + [eframe/egui](https://github.com/emilk/egui) 构建，单文件绿色运行，无需安装。

## 功能特性

- **集中管理**：自动扫描程序目录下的 `apps` 文件夹，识别 `.exe` 和 `.lnk` 快捷方式，并解析快捷方式的真实目标。
- **图标显示**：通过 Windows Shell API 提取程序图标并缓存，加载一次后复用。
- **两种视图**：网格视图与列表视图，随时切换。
- **实时搜索**：按名称过滤，预计算小写索引，输入时即时响应。
- **键盘操作**：方向键选择、Enter 启动、F5 刷新，搜索框内同样可用。
- **右键菜单**：打开、以管理员身份运行、打开文件位置、刷新列表。
- **中文字体**：启动时自动加载系统自带的中文字体（微软雅黑 / 黑体 / 宋体）。
- **开箱即用**：`apps` 目录不存在时自动创建并给出引导提示，不会白屏。

## 使用方法

1. 运行 `qibox.exe`。
2. 首次启动会在 exe 同级目录自动创建 `apps` 文件夹，并在界面上显示其路径。
3. 把常用的 `.exe` 程序或 `.lnk` 快捷方式放进 `apps` 文件夹。
4. 点击界面上的「↻ 刷新」或按 `F5` 重新扫描。

### 快捷键

| 按键 | 功能 |
| --- | --- |
| `↑` / `↓` | 上下移动选中项（网格中按行移动） |
| `←` / `→` | 网格中左右移动选中项 |
| `Enter` | 启动当前选中项 |
| `F5` | 重新扫描 `apps` 目录 |

## 从源码构建

需要 Rust 工具链（stable）。本项目仅支持 Windows。

```bash
# 调试构建
cargo run

# 发布构建
cargo build --release
```

产物在 `target/release/my_app.exe`。

### 交叉编译（Linux / CI）

在 Ubuntu 上交叉编译 Windows 版本：

```bash
sudo apt-get install -y mingw-w64
rustup target add x86_64-pc-windows-gnu
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc
cargo build --release --target x86_64-pc-windows-gnu
```

## 自动构建与发布

仓库配置了 GitHub Actions（`.github/workflows/build-release.yml`）：

- 在 Ubuntu 上交叉编译 Windows x86_64 版本；
- **仅手动触发**：需在 Actions 页面点击 "Run workflow"，push 代码不会触发；
- 构建完成后上传 artifact，并创建 GitHub Release，包含 `qibox.exe` 与 `qibox-windows-x86_64.zip`；
- 触发时可选择填写 Release 标签（如 `v0.1.0`），留空则按时间戳自动生成。
