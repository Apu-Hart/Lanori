<p align="center">
  <img src="docs/assets/logo.png" alt="Lanori Logo" width="84">
</p>

<h1 align="center">Lanori</h1>

<p align="center">
  给 Minecraft Java 版玩家用的 Windows 桌面联机工具
</p>

你好呀，这里是 Lanori (｡･ω･｡)

想和朋友一起玩 Minecraft Java 版，又不想专门租服务器或者折腾端口转发的话，可以试试它

Lanori 基于 [Terracotta](https://github.com/burningtnt/Terracotta) 二次开发，底层联机使用随附定制的 [EasyTier](https://github.com/EasyTier/EasyTier) 内核

免责声明：`本软件为第三方工具，与 Mojang、Microsoft 或 Minecraft 官方无关`

## 下载

- 正式发行入口：[GitHub Releases](https://github.com/Apu-Hart/Lanori/releases/latest)
- 当前支持平台：Windows 10 / 11 x64（尚未提供 Linux 或 macOS 发行包）
- 线上更新与公告通道：`https://wihe.dpdns.org`（应用内支持签名校验）

## 界面预览

<table>
  <tr>
    <td width="50%"><img src="docs/assets/screenshots/home.png" alt="软件主页" width="100%"></td>
    <td width="50%"><img src="docs/assets/screenshots/create-room.png" alt="创建房间" width="100%"></td>
  </tr>
  <tr>
    <td width="50%"><img src="docs/assets/screenshots/join-room.png" alt="加入房间" width="100%"></td>
    <td width="50%"><img src="docs/assets/screenshots/theme-settings.png" alt="设置页" width="100%"></td>
  </tr>
</table>

## 怎么联机

第一次打开可以选择「我是新手」或「我是老手」，挑一个喜欢的主题（深海、暮莓、松影）——鼠标悬停在主题卡片上就可以实时预览整套界面效果 (｡･ω･｡)，选好后再设置玩家名字就行。本地配置保存在 `%APPDATA%/Lanori/config/lanori.db`（会自动兼容旧版 `%APPDATA%/TerraLink/config/terralink.db`）

- **房主开房**：先在 Minecraft Java 版里进入存档，按 `Esc` 点击「对局域网开放」；如果想关闭 PVP，可以搭配 [更高级联机设置](https://www.mcmod.cn/class/4498.html) 在开放局域网界面里调节（作者实测双方均使用正版账号时，无需关闭正版验证即可加入对方的局域网世界）。回到 Lanori 点「创建房间」，填好房间名和人数上限（进房后也能在房间页面调整上限），复制邀请码发给朋友；不玩时关闭房间或退出游戏即可
- **房客进房**：在 Lanori 点「加入房间」粘贴邀请码，进入房间后打开 Minecraft「多人游戏」，双击列表里出现的 `Lanori-双击加入房间` 就能进服，不玩时离开房间或关闭软件即可

## 其他功能

- **皮肤浏览与下载**：支持浏览 [LittleSkin](https://littleskin.cn/) 公开皮肤目录，也支持按玩家名或 UUID 查询 Minecraft Java 版正版皮肤，可在软件内 3D 拖拽预览并保存到本地（软件不会上传皮肤，单张皮肤授权及原创/转载标注以原作者与 LittleSkin 站点为准）
- **三套主题与实时联动**：内置深海、暮莓、松影三套主题，切换时同步更新窗口背景、液态玻璃面板、图标、任务栏与系统托盘图标
- **联机互助**：默认关闭，开启前需要手动确认，用于在房间内分担中继转发并可随时停用或调整限速
- **系统托盘与日志导出**：支持托盘常驻、软件内检查更新/查看公告，以及通过右上角菜单快速打开日志目录或导出日志

## 常见问题

**Q：界面黑屏或显示不正常怎么办？**
A：默认使用 WGPU 硬件渲染，遇到显卡驱动兼容问题时，可以设置环境变量 `ICED_BACKEND=tiny-skia` 后重启，改用 CPU 软件渲染（速度会稍慢一些）

**Q：多人游戏列表里找不到房间怎么办？**
A：先确认房主已经在 Minecraft 里开启「对局域网开放」，双方的游戏版本和 Mod 列表保持一致；首次弹出 Windows 防火墙提示时记得点击「允许访问」，不要直接关闭整个 Windows 防火墙，如果仍找不到可以检查代理、VPN 或虚拟网卡是否干扰了局域网广播

**Q：遇到问题或安全漏洞怎么反馈？**
A：点击软件右上角下拉菜单打开日志目录或导出最新日志，附上复现步骤提交到 [GitHub Issues](https://github.com/Apu-Hart/Lanori/issues)；如涉及安全问题请通过 [GitHub Security Advisories](https://github.com/Apu-Hart/Lanori/security/advisories) 私密反馈

## 从源码构建

Lanori 使用 Rust 2024 开发，目前桌面端构建目标为 `x86_64-pc-windows-gnu`，依赖版本由 `Cargo.lock` 锁定

构建前请准备：

- Rust 与 `x86_64-pc-windows-gnu` 工具链
- `x86_64` MinGW-w64（或 Zig C 编译器）
- 兼容的 LLVM / `libclang`（`LIBCLANG_PATH`）
- Protobuf 编译器（`protoc` / `PROTOC`）

在项目根目录执行：

```powershell
# 1. 构建定制 EasyTier 内核
.\scripts\build-core.ps1

# 2. 构建 Lanori 桌面端
$env:TERRALINK_ASSETS_DIR = (Resolve-Path './core-target/release').Path
.\scripts\build-local.ps1 -CargoArgs @('build','--locked','--release','--bin','lanori')
```

构建完成后，程序位于 `target/release/lanori.exe`

Windows 版本默认以无 TUN 模式运行，无需额外安装 Npcap、WinDivert 或 Wintun

<details>
<summary>其他构建说明</summary>

- 使用 `Cargo.lock` 锁定依赖版本，请保留 `--locked`
- 可通过 `-TargetDir` 指定内核或本地构建输出目录
- 使用 Zig 编译 C 依赖时，需设置 `CC='zig cc -target x86_64-windows-gnu'`、`CRATE_CC_NO_DEFAULTS=1`，并按需配置 `CARGO_TARGET_X86_64_PC_WINDOWS_GNU_WINDRES_PATH` 与 `CARGO_TARGET_X86_64_PC_WINDOWS_GNU_AR`
- 必要时通过 `LIBCLANG_PATH` 与 `PROTOC` 指定工具路径
- Iced 与 Windows 输入法补丁说明见 [IME-BACKPORT.md](vendor/IME-BACKPORT.md)

</details>

## 项目结构

```text
Lanori/
├─ src/                 Rust 桌面端源码（界面、WGPU 渲染、房间认证、局域网扫描、皮肤、更新与托盘）
├─ easytier-candidate/  独立 Cargo 工程维护的定制 EasyTier 内核与命令行源码
├─ vendor/              锁定版本的 iced_* 本地补丁与上游 MIT 许可
├─ assets/              关于页素材与内置字体（Lanori Sans）
├─ docs/                第三方组件声明与界面截图资源
├─ scripts/             内核编译、本地构建、分发 Worker、校验与签名发布脚本
├─ licenses/            上游项目与全部依赖许可证正文
├─ build/               Windows 图标与 asInvoker 应用清单
├─ timestamp/           构建时间戳工作区 crate
└─ ffi/                 平台 FFI 相关定义
```

## 鸣谢与许可证

感谢这些原作者的付出：

- [Terracotta](https://github.com/burningtnt/Terracotta) 原作者与贡献者 — 项目二次开发基础
- [EasyTier](https://github.com/EasyTier/EasyTier) 原作者与贡献者 — 定制联机内核基础
- [Iced](https://github.com/iced-rs/iced)、[wgpu](https://github.com/gfx-rs/wgpu)、[Tiny-Skia](https://github.com/linebender/tiny-skia)、[reqwest](https://github.com/seanmonstar/reqwest)、[SQLite](https://sqlite.org/) 等核心依赖作者
- [Noto CJK / Source Han Sans](https://github.com/notofonts/noto-cjk) — 内置字体 `Lanori Sans` 基于 Adobe / Google 常规字重静态衍生，保留原始 Adobe 版权并遵循 SIL OFL 1.1
- [LittleSkin](https://littleskin.cn/) 与 Mojang 官方公开皮肤接口 — 皮肤浏览与正版查询来源（[Blessing Skin](https://github.com/bs-community/blessing-skin-server) 仅作为公开接口结构研究参考）

许可证说明：

- 主程序沿用 Terracotta 的 [AGPL-3.0-or-later](LICENSE)（原版 Terracotta README 中的例外条款仅适用于未修改版本）
- 定制 EasyTier 内核沿用 [LGPL-3.0](easytier-candidate/LICENSE)，随附 [LGPL-3.0](licenses/LICENSE-EasyTier-LGPL.txt) 与 [GPL-3.0](licenses/LICENSE-GPL-3.0.txt) 正文
- `vendor/` 下的 Iced 本地补丁保留各自上游 `MIT` 许可证
- 内置字体 `assets/fonts/LanoriSans-Regular.ttf` 遵循 [SIL OFL 1.1](assets/fonts/OFL-LanoriSans.txt)

完整第三方依赖版本清单、修改说明与许可正文索引见 [THIRD_PARTY_NOTICES.md](docs/THIRD_PARTY_NOTICES.md) 和 `licenses/` 目录

如果 Lanori 帮你和朋友顺利玩上了游戏，那就很开心啦 (´▽｀)
