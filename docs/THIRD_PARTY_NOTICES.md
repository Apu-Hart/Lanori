# 第三方组件与许可证

这里记录 Lanori `0.4.8` 使用的开源项目、依赖、字体及外部服务，版本与许可信息以 `Cargo.toml`、`Cargo.lock`、`vendor/`、`assets/`、`licenses/` 和实际源码为依据

## 主要组件

| 组件 | 当前版本 | 许可证 | 许可正文 |
| --- | --- | --- | --- |
| Terracotta（项目基础与二次开发） | v0.4.2 衍生 | AGPL-3.0-or-later | [LICENSE](../licenses/LICENSE-Terracotta-AGPL.txt) |
| EasyTier（定制联机内核 `easytier-candidate`） | v2.5.0-terralink.0.4.6 | LGPL-3.0 | [LGPL-3.0](../licenses/LICENSE-EasyTier-LGPL.txt) · [GPL-3.0](../licenses/LICENSE-GPL-3.0.txt) |
| Iced | 0.13.1 | MIT | [LICENSE](../licenses/desktop/iced-LICENSE) |
| iced_wgpu（含本地背景采样补丁） | 0.13.5 | MIT | [LICENSE](../vendor/iced_wgpu/LICENSE) |
| iced_widget（含本地插入光标与输入焦点动画） | 0.13.4 | MIT | [LICENSE](../vendor/iced_widget/LICENSE) |
| iced_winit（Windows IME 补丁） | 0.13.0 | MIT | [LICENSE](../vendor/iced_winit/LICENSE) |
| wgpu | 0.19.4 | MIT 或 Apache-2.0 | [MIT](../licenses/desktop/wgpu-MIT) · [Apache-2.0](../licenses/desktop/wgpu-APACHE) |
| Tiny-Skia | 0.11.4 | BSD-3-Clause | [LICENSE](../licenses/desktop/tiny-skia-LICENSE) |
| Tokio | 1.54.1 | MIT | crates.io / Cargo.lock |
| reqwest | 0.12.28 | MIT 或 Apache-2.0 | [MIT](../licenses/desktop/reqwest-MIT) · [Apache-2.0](../licenses/desktop/reqwest-APACHE) |
| rustls / tokio-rustls | 0.23.46 / 0.26.6 | Apache-2.0 / ISC / MIT | crates.io / Cargo.lock |
| ring | 0.17.14 | Apache-2.0 AND ISC | crates.io / Cargo.lock |
| ed25519-dalek | 2.2.0 | BSD-3-Clause | crates.io / Cargo.lock |
| image | 0.24.9 | MIT 或 Apache-2.0 | [MIT](../licenses/desktop/image-MIT) · [Apache-2.0](../licenses/desktop/image-APACHE) |
| Serde / serde_json | 1.0.229 / 1.0.154 | MIT 或 Apache-2.0 | crates.io / Cargo.lock |
| native-dialog | 0.9.7 | MIT | [LICENSE](../licenses/desktop/native-dialog-LICENSE) |
| wfd | 0.1.8 | MIT | [LICENSE](../licenses/desktop/wfd-LICENSE) |
| clipboard-win | 5.4.3 | BSL-1.0 | crates.io / Cargo.lock |
| winapi | 0.3.9 | MIT 或 Apache-2.0 | [MIT](../licenses/desktop/winapi-MIT) · [Apache-2.0](../licenses/desktop/winapi-APACHE) |
| rusqlite / libsqlite3-sys | 0.35.0 / 0.33.0 | MIT | [MIT](../licenses/desktop/rusqlite-LICENSE) |
| SQLite（随应用静态构建） | 3.49.1 | Public Domain | [SQLite Copyright](https://sqlite.org/copyright.html) |
| unicode-segmentation | 1.13.3 | MIT 或 Apache-2.0 | [MIT](../licenses/desktop/unicode-segmentation-MIT) · [Apache-2.0](../licenses/desktop/unicode-segmentation-APACHE) |
| Lanori Sans（Noto Sans SC / Source Han Sans 常规字重静态衍生） | 2.04 | SIL OFL 1.1 | [OFL 与 Adobe 版权](../assets/fonts/OFL-LanoriSans.txt) |

上表依据锁定依赖、Cargo 元数据及随附许可整理，Terracotta、EasyTier 与 GPL 许可正文均位于 `licenses/` 目录

原项目的标志及版权声明予以保留，中文字体保留 Adobe 原始版权及保留字体名声明

## 上游项目与修改说明

| 项目 | 主页 / 源码地址 | 与 Lanori 的关系 | 修改与归属说明 | 许可证 |
| --- | --- | --- | --- | --- |
| **Terracotta** | https://github.com/burningtnt/Terracotta | 项目基础与二次开发 | 沿用 Minecraft 局域网扫描、Scaffolding 协议及房间控制结构，保留原 `LICENSE` 与作者版权注释；上游 README 中的 AGPL 例外仅适用于未修改版本，不自动适用于 Lanori 的衍生代码及二进制分发 | `AGPL-3.0-or-later` |
| **EasyTier** | https://github.com/EasyTier/EasyTier | 定制联机内核 (`easytier-candidate`) | 提供 P2P 组网、NAT 穿透、虚拟路由、KCP/TCP 传输及节点中继；Lanori 对端到端会话加密、联机互助（中继限速与授权撤销同步）、网络变化监听、按需拓扑优先、自适应压缩流隔离及运行时网络出口 RPC 进行了定制 | `LGPL-3.0` |
| **iced_wgpu** (`vendor/iced_wgpu`) | https://github.com/iced-rs/iced | 本地源码补丁 (v0.13.5) | 新增离屏背景采样（`src/backdrop_capture.rs`）及硬件适配器探测上报，用于液态玻璃实时模糊与开屏对焦，保留原 `LICENSE` 与版权声明 | `MIT` |
| **iced_widget** (`vendor/iced_widget`) | https://github.com/iced-rs/iced | 本地源码补丁 (v0.13.4) | 扩展输入框插入光标与焦点动画，保留原 `LICENSE` 与版权声明 | `MIT` |
| **iced_core / iced_runtime / iced_winit** (`vendor/`) | https://github.com/iced-rs/iced | 本地源码补丁 (v0.13.2 / v0.13.2 / v0.13.0) | 移植 Windows IME 输入法支持，详见 [IME-BACKPORT.md](../vendor/IME-BACKPORT.md)，保留各自原 `LICENSE` 与版权声明 | `MIT` |

## 核心依赖

依赖版本以 `Cargo.lock` 为准

### 界面与渲染

| 组件 | 锁定版本 | 主页 / 源码地址 | 实际用途 | 许可证 |
| --- | --- | --- | --- | --- |
| `iced` | `0.13.1` | https://github.com/iced-rs/iced | Rust 原生桌面界面框架、控件、布局与事件循环 | `MIT` |
| `wgpu` | `0.19.4` | https://github.com/gfx-rs/wgpu | GPU 渲染后端，驱动自定义 WGSL 液态玻璃、高斯模糊与 3D 皮肤预览 | `MIT OR Apache-2.0` |
| `tiny-skia` | `0.11.4` | https://github.com/linebender/tiny-skia | 2D CPU 软件渲染回退后端 | `BSD-3-Clause` |
| `winit` | `0.30.13` | https://github.com/rust-windowing/winit | 底层窗口创建与输入事件 (由 `iced` 引入) | `Apache-2.0` |
| `cosmic-text` | `0.12.1` | https://github.com/pop-os/cosmic-text | 文本塑形与字体排版 (由 `iced` 引入) | `MIT OR Apache-2.0` |
| `bytemuck` | `1.25.2` | https://github.com/Lokathor/bytemuck | GPU Uniform 与顶点缓冲区零拷贝字节转换 | `Zlib OR Apache-2.0 OR MIT` |
| `image` | `0.24.9` | https://github.com/image-rs/image | 皮肤 PNG/JPEG/WebP 解码、像素读取、外层透明检测与缩略图处理 | `MIT OR Apache-2.0` |
| `unicode-segmentation` | `1.13.3` | https://github.com/unicode-rs/unicode-segmentation | 房间名与输入文本的字素簇截断与编辑 | `MIT OR Apache-2.0` |

Windows 输入法补丁基于 `iced_winit 0.13.0`（上游提交 `9458967963411b04dd8d41aa06b6349fbeb7a1f6`），配合 `iced_widget 0.13.4` 支持 IME 多字符插入，许可正文见 `vendor/iced_winit/LICENSE`

### 网络与异步运行时

| 组件 | 锁定版本 | 主页 / 源码地址 | 实际用途 | 许可证 |
| --- | --- | --- | --- | --- |
| `tokio` | `1.54.1` | https://github.com/tokio-rs/tokio | 多线程异步运行时、TCP/UDP 代理与后台任务调度 | `MIT` |
| `futures` | `0.3.34` | https://github.com/rust-lang/futures-rs | 异步流与 Future 组合工具 | `MIT OR Apache-2.0` |
| `reqwest` | `0.12.28` | https://github.com/seanmonstar/reqwest | 访问 LittleSkin 与 Mojang 公开皮肤接口 (使用 `rustls-tls`) | `MIT OR Apache-2.0` |
| `socket2` | `0.6.5` | https://github.com/rust-lang/socket2 | 底层套接字选项配置与多网卡源地址绑定 | `MIT OR Apache-2.0` |
| `local-ip-address` | `0.6.13` | https://github.com/LeoBorai/local-ip-address | 本机网络接口与局域网 IP 枚举 | `MIT OR Apache-2.0` |
| `parking_lot` | `0.12.5` | https://github.com/Amanieu/parking_lot | 轻量互斥锁与读写锁 (调度器与共享状态) | `MIT OR Apache-2.0` |

### 加密与安全

| 组件 | 锁定版本 | 主页 / 源码地址 | 实际用途 | 许可证 |
| --- | --- | --- | --- | --- |
| `rustls` | `0.23.46` | https://github.com/rustls/rustls | 房间控制与游戏代理的 TLS 1.3 加密与证书固定校验 | `Apache-2.0 OR ISC OR MIT` |
| `tokio-rustls` | `0.26.6` | https://github.com/rustls/tokio-rustls | `rustls` 的 Tokio 异步流适配 | `MIT OR Apache-2.0` |
| `ring` | `0.17.14` | https://github.com/briansmith/ring | `rustls` 与 `rcgen` 底层密码学原语 | `Apache-2.0 AND ISC` |
| `rcgen` | `0.13.2` | https://github.com/rustls/rcgen | 房主会话自签名临时 TLS 证书生成 | `MIT OR Apache-2.0` |
| `ed25519-dalek` | `2.2.0` | https://github.com/dalek-cryptography/curve25519-dalek | 本机联机身份密钥与房间邀请签名/验签 | `BSD-3-Clause` |
| `sha2` | `0.10.9` | https://github.com/RustCrypto/hashes | 皮肤完整纹理指纹、资产校验与 HMAC 密钥派生 | `MIT OR Apache-2.0` |
| `sha1` | `0.10.7` | https://github.com/RustCrypto/hashes | 历史协议兼容与哈希校验 | `MIT OR Apache-2.0` |
| `rand_chacha` / `rand_core` | `0.3.1` / `0.6.4` (直依 `0.9`) | https://github.com/rust-random/rand | 邀请码、会话随机数与 IPC 令牌的密码学随机生成 | `MIT OR Apache-2.0` |
| `zeroize` | `1.9.2` | https://github.com/RustCrypto/utils | 敏感私钥内存清零 | `Apache-2.0 OR MIT` |

### 本地存储、压缩与序列化

| 组件 | 锁定版本 | 主页 / 源码地址 | 实际用途 | 许可证 |
| --- | --- | --- | --- | --- |
| `rusqlite` / `libsqlite3-sys` | `0.35.0` / `0.33.0` | https://github.com/rusqlite/rusqlite | Rust 与嵌入式 SQLite 数据库接口 | `MIT` |
| **SQLite** (静态构建) | `3.49.1` | https://sqlite.org/ | 嵌入式本地配置数据库引擎 (`lanori.db`，兼容旧版 `terralink.db`) | `Public Domain` |
| `serde` / `serde_json` | `1.0.229` / `1.0.154` | https://github.com/serde-rs/serde | 配置、房间协议、IPC 与皮肤 API 的 JSON 序列化/反序列化 | `MIT OR Apache-2.0` |
| `flate2` | `1.1.11` | https://github.com/rust-lang/flate2-rs | 内置字体的 Zlib 压缩与运行时解压 | `MIT OR Apache-2.0` |
| `sevenz-rust2` | `0.18.0` | https://github.com/hasenbanck/sevenz-rust | 内置 EasyTier 运行时与许可文件的 7z 打包与按需释放 | `Apache-2.0` |
| `zip` | `8.6.0` | https://github.com/zip-rs/zip2 | Windows 日志导出 ZIP 打包 | `MIT` |
| `zstd` | `0.13.5` | https://github.com/gyscos/zstd-rs | EasyTier 定制内核数据压缩传输 (内核侧依赖) | `BSD-3-Clause` |
| `base64` / `hex` / `chrono` / `num-bigint` | `0.22` / `0.4.3` / `0.4.45` / `0.4.8` | crates.io | 编码转换、时间戳计算与协议数值处理 | `MIT OR Apache-2.0` |
| `toml` | `0.8.23` (构建依赖 `0.9.4`) | https://github.com/toml-rs/toml | `build.rs` 读取项目与内核版本元数据 | `MIT OR Apache-2.0` |

### 系统与平台支持

| 组件 | 锁定版本 | 主页 / 源码地址 | 实际用途 | 许可证 |
| --- | --- | --- | --- | --- |
| `winapi` | `0.3.9` | https://github.com/retep998/winapi-rs | Windows DPAPI、DWM 材质、系统托盘、单实例互斥锁、TCP 监听表与 IP Helper | `MIT OR Apache-2.0` |
| `wfd` | `0.1.8` | https://github.com/ben-wallis/wfd | Windows 原生文件保存/打开对话框 (皮肤 PNG 保存) | `MIT` |
| `clipboard-win` | `5.4.3` | https://github.com/DoumanAsh/clipboard-win | Windows 剪贴板邀请码复制与粘贴 | `BSL-1.0` |
| `native-dialog` | `0.9.7` | https://github.com/balthild/native-dialog-rs | 非 Windows 桌面端系统文件对话框接口 | `MIT` |
| `open` | `5.4.5` | https://github.com/Byron/open-rs | 打开外部网页链接与本地日志目录 | `MIT` |
| `winresource` | `0.1.34` | https://github.com/BenjaminRi/winresource | Windows 构建时嵌入程序图标、版本信息与 `asInvoker` 清单 | `MIT` |
| `objc2` / `objc2-app-kit` / `objc2-foundation` | `0.6.5` / `0.3.2` / `0.3.2` | https://github.com/madsmtm/objc2 | macOS 平台适配编译边界 | `MIT` / `Zlib OR Apache-2.0 OR MIT` |
| `libc` / `cfg-if` / `lazy_static` | `0.2.191` / `1.0.5` / `1.5.1` | crates.io | 系统 FFI、条件编译与全局静态初始化 | `MIT OR Apache-2.0` |

## 字体与素材

| 资源 / 模块 | 来源与归属 | 说明 | 许可证 |
| --- | --- | --- | --- |
| **Lanori Sans** (`assets/fonts/LanoriSans-Regular.ttf`) | 基于 Adobe / Google Noto Sans SC (Source Han Sans) 常规字重静态衍生 | 保留原始版权声明 `Copyright 2014–2021 Adobe (http://www.adobe.com/), with Reserved Font Name 'Source'`；按 SIL OFL 1.1 第 3 条要求，衍生字体不得使用保留名称 `Source` 而更名为 `Lanori Sans`，字体字形版权归原作者所有，不归 Apu-Hart 原创 | `SIL OFL 1.1` (正文见 `assets/fonts/OFL-LanoriSans.txt`) |

### 关于页素材

- `Apu-Hart.png` 来自 [Apu-Hart 的 GitHub 头像](https://github.com/Apu-Hart)，经本人同意用于作者栏
- `EasyTier.png` 取自随附的 [EasyTier GUI 图标](../easytier-candidate/easytier-gui/src-tauri/icons/icon.png)，随附 [EasyTier 上游许可](../licenses/LICENSE-EasyTier-LGPL.txt)
- `Iced.svg` 取自 Iced 0.13.1 的 `docs/logo.svg`，随附 [Iced MIT 许可](../licenses/desktop/iced-LICENSE)
- `github-mark.svg` 取自 Primer Octicons v19.19.0 的 `mark-github-24.svg`，随附 [Octicons MIT 许可](../licenses/desktop/octicons-MIT)

## 外部服务

### 在线接口

- **LittleSkin** (https://littleskin.cn/)：用于浏览公开皮肤、查看材质来源及下载皮肤，不属于 Lanori 自营服务，也无官方合作关系；皮肤的使用、修改与再分发请遵循原作者及站点的许可声明
- **Mojang / Minecraft 官方公开接口**: 通过 `api.mojang.com`、`sessionserver.mojang.com`、`textures.minecraft.net` 查询玩家当前公开的 Java Edition 皮肤

### 参考项目

- **Blessing Skin** (https://github.com/bs-community/blessing-skin-server)：仅用于研究 LittleSkin 公开接口结构，未引入源码或运行依赖

## 分发与许可说明

- **Terracotta**：Lanori 基于 `AGPL-3.0-or-later` 许可的 Terracotta 修改开发，上游 README 中的 AGPL 额外例外仅限未修改版本，分发 Lanori 衍生二进制时需同步提供对应完整源码及许可正文
- **第三方许可**：`MIT`、`Apache-2.0`、`BSD-3-Clause`、`Zlib`、`BSL-1.0`、`Public Domain` 与 `LGPL-3.0` 组件须按各自许可条件与 `AGPL-3.0-or-later` 项目一同分发；`ring` 采用 `Apache-2.0 AND ISC`（含 OpenSSL/BoringSSL 衍生条款），发行包需保留对应版权及许可声明
- **字体**：按照 `SIL OFL 1.1`，字体可随软件分发，但不得单独出售字体文件本身，每份发行包须保留 `OFL-LanoriSans.txt` 中的 Adobe 版权及 OFL 正文
- **Npcap**：Windows 内核通过 IP Helper 枚举网卡，默认不启用原始帧捕获，随附运行时不包含 Npcap 二进制或导入库（[Npcap 授权](https://npcap.com/oem/)）
- **encoding-utils 0.1.0**：仅用于上游可选的系统服务管理，不在 Lanori 默认 Windows 构建依赖图中；锁文件保留该可选依赖的固定版本，Cargo 元数据声明为 MIT，但对应提交中未找到独立许可正文，启用或另行分发前需核实授权（[固定提交](https://github.com/greenhat616/encoding-utils/tree/f029c6e1eec8153c4d06e872b3ca9a88d90db174)）
