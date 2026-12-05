# NREL

NREL 是一个在终端里运行的 Minecraft 启动器，全屏文本界面，支持键盘和鼠标。

## 功能

- **多语言**：简体中文、繁體中文、文言、English。首次启动选择语言，之后可在设置中切换；简体中文内置，其余语言从仓库的 `lang/` 目录获取。界面语言同时决定游戏内语言和 Wiki 跳转站点。
- **版本管理**：版本列表优先读本地缓存，启动器打开后立即可用，后台再静默刷新；支持「全部 / 已安装 / 本地」筛选。除官方版本外，还会合并未列出版本（UVMC 特供）。
- **账户**：离线登录与微软登录。微软登录使用设备码，登录状态会保存。
- **下载安装**：可选官方源或 BMCLAPI 镜像，进度条平滑显示，支持取消。
- **最新版本内容**：自动从版本列表取最新正式版，可直接打开对应的官网日志或 Minecraft Wiki（按界面语言切换站点）。
- **后台任务**：版本列表、语言文件、更新检查、GitHub 加速都不会阻塞界面启动。
- **更新检查**：后台检查新版本，按设置自动安装或询问；安装后自动重启启动器。
- **GitHub 加速**：开启后通过 hosts 加速 GitHub 访问，需要管理员 / root 权限。
- **游戏独立进程**：关闭启动器后游戏继续运行。
- **日志**：记录在 `.nrel-cache/logs/`，包含启动、下载、后台任务与异常退出；错误级日志会以 `[ERROR] 内容` 的形式在界面底部显示 3 秒。

## 操作

- 主界面按 `Esc` 不会退出，退出请选「退出」。
- 版本选择界面：`F5` 刷新，`Tab` 切换筛选，点击版本直接启动。
- 设置中可调整内存、Java 路径、下载源、版本隔离、更新模式、界面语言等，也可以清理启动器缓存（保留日志）。
- 版本隔离默认开启：每个版本使用 `versions/<版本ID>` 作为独立游戏目录，存档、模组、配置互不影响；关闭后共用 `.minecraft`。

## 运行

需要自行安装 Java。启动器会依次查找 `JAVA_HOME`、`PATH` 和常见安装目录，找不到时可在设置中手动选择 Java 可执行文件。

## 构建

需要 Rust 1.88 或更高版本（项目使用 edition 2024）。

### Windows

```powershell
.\build.ps1
```

脚本会编译、用 UPX 压缩，并输出 `dist\nrel-win-<arch>.exe`。

### Linux

先安装 Rust 1.88+（建议用 rustup，发行版自带的通常过旧）：

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"
```

再按发行版安装编译工具、OpenSSL 开发包和 UPX：

```bash
# Debian / Ubuntu
sudo apt install -y build-essential pkg-config libssl-dev upx-ucl

# Fedora / RHEL
sudo dnf install -y gcc make pkgconf-pkg-config openssl-devel upx

# Arch Linux
sudo pacman -S --needed base-devel pkgconf openssl upx

# openSUSE
sudo zypper install -y gcc make pkg-config libopenssl-devel upx
```

然后构建：

```bash
./build.sh
```

输出 `dist/nrel-linux-<arch>`。运行需要系统的 OpenSSL（Debian/Ubuntu 为 `libssl3`），常见发行版默认已安装。

### 产物命名

按编译平台和 CPU 架构命名：

| 平台 | 文件名 |
| --- | --- |
| Windows x86_64 | `nrel-win-x86_64.exe` |
| Windows ARM64 | `nrel-win-arm64.exe` |
| Linux x86_64 | `nrel-linux-x86_64` |
| Linux ARM64 | `nrel-linux-arm64` |
| macOS x86_64 | `nrel-macos-x86_64` |
| macOS ARM64 | `nrel-macos-arm64` |

目前主要支持 Windows 与 Linux；macOS 的构建脚本与命名已就绪，但未经过实际测试。

## 目录

- `config.json`：启动器配置
- `.minecraft`：游戏目录（默认）
- `.nrel-cache`：版本列表、语言文件、日志等缓存
- `.nrel-cache/logs/YYYYMMDD-hh-mm-ss.log`：每次启动一份日志
