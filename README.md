# LFCopy —— 局域网文件拷贝

Rust + egui 实现的「服务器 / 客户端一体」文件传输工具：面向**大量、大体积**文件，
传输时按 4 MiB 分块，**逐块 blake3 校验、校验失败立即重传**，传完即校验完，
结束时再用 `fsync` 落盘并输出 JSON 校验报告。

![主界面](docs/screenshot-main.png)

## 特性

- **一体化**：同一个程序既能监听端口接收，也能连接对端发送。界面顶部是监听区，左侧是连接/发送区。
- **边传边校验**：每块数据自带 blake3 摘要，接收端先校验再落盘；不一致立刻回 NACK，发送端按偏移重读重传。
- **高吞吐**：4 MiB 块 + 8 块滑动窗口（可调），单连接流水线，避免"发一块等一块"的空转。
- **免二次扫盘**：接收端在写盘的同时累计整文件哈希，文件写完即可与发送端对账，不再扫一遍磁盘。
- **可跳过**：接收端按「大小 + 修改时间」预检，已存在的文件直接跳过，省下无效流量。
- **落盘安全**：先写 `.lfcopy-part` 临时文件，成功才重命名；结束 `fsync` 后才算完成。
- **路径安全**：拒绝 `..`、绝对路径、盘符、Windows 保留名/非法字符，防止写到目标目录之外。
- **中文界面**：自动加载系统中文字体（微软雅黑 / 苹方 / Noto CJK），不会出现方块。
- **报告**：两端都生成 `lfcopy-report-*.json`，含每文件哈希、失败原因、重传统计。

| 接收确认 | 选择保存目录 |
| --- | --- |
| ![连接请求](docs/screenshot-incoming.png) | ![选择目录](docs/screenshot-dest.png) |

| 传输进度 | 校验报告 |
| --- | --- |
| ![进度](docs/screenshot-progress.png) | ![报告](docs/screenshot-report.png) |

## 快速开始

要求：Rust **1.88+**（使用了 edition 2024 与 let-chains）。

**直接使用现成的 exe（推荐）**：`dist\LFCopy.exe` —— 单个文件，双击即用，不需要安装、不弹命令框。

自己构建：

```powershell
cargo build --release
# 产物：target\release\lfcopy.exe（可复制到任意机器，改名为 LFCopy.exe 即可）
```

`target\release\lfcopy.exe` 与 `dist\LFCopy.exe` 是同一个文件，后者只是便于分发的副本。

两台机器互传：

1. 机器 A 打开程序，把「监听端口」设为 `7878`，点 **开始监听**（Windows 首次会弹防火墙提示，
   需允许「专用网络」）。
2. 机器 B 打开程序，填写 A 的 IP 与端口，点 **连接**。
3. A 弹出「连接请求」，点 **同意**。
4. B 在文件浏览器里勾选要发的文件/文件夹（可跨目录，多个文件夹保留各自层级）。
5. B 点 **发送** → A 弹出「选择保存目录」，进入目标文件夹后点 **选择此目录**。
6. 两端同时显示进度；完成后弹出校验报告，可点「保存报告到文件」。

> 发送按钮在连接成功前是灰色不可点的，符合"先连接、再发送"的交互约定。

### 关于控制台窗口

- **release 构建使用 Windows GUI 子系统**：双击 exe 不会出现黑色命令框；
  启动失败时会弹一个错误消息框，而不是静默退出。
- **debug 构建保留控制台**，方便 `cargo run` 时看日志。
- `--selftest` / `--serve` / `--send` / `--help` 仍可用：程序会附到父控制台输出。
  由于 GUI 子系统的进程不会阻塞终端，建议用管道让 PowerShell 等它结束：

  ```powershell
  .\dist\LFCopy.exe --selftest | Out-Host
  .\dist\LFCopy.exe --help | Out-Host
  ```

  在计划任务等没有控制台的场景下运行无界面模式，输出会被静默丢弃，不会报错。

## 命令行

```
lfcopy [选项]                       启动图形界面
lfcopy --listen --port 7878         启动并立即监听
lfcopy --peer 192.168.1.9           启动并立即连接
lfcopy --serve D:\incoming          无界面接收（自动同意、自动存盘）
lfcopy --send D:\data --peer IP     无界面发送
lfcopy --selftest                   本机端到端自检
lfcopy --screenshot a.png           渲染一帧界面并截图后退出
```

| 选项 | 说明 |
| --- | --- |
| `-p, --port <PORT>` | 端口，默认 7878 |
| `--peer <IP>` | 对端 IP |
| `--listen` | 启动后立即监听 |
| `--chunk <MiB>` | 分块大小，默认 4 MiB（1–16） |
| `--window <N>` | 未确认块上限，默认 8 |
| `--no-fsync` | 关闭结束时的刷盘（更快，但"校验通过"不等于"已持久化"） |
| `--serve <DIR>` | 无界面接收，自动接受到 `DIR` |
| `--send <PATH>` | 无界面发送一个路径（可重复） |
| `--selftest` | 本机自检：真实 TCP + 真实文件 + 第二轮跳过验证 |
| `--demo <STATE>` | 调试构建专用：预置界面状态用于截图（`incoming`/`dest`/`progress`/`report`） |

无界面模式示例（适合脚本或服务器到服务器）：

```powershell
# 接收端
lfcopy --serve D:\incoming --port 7878

# 发送端
lfcopy --send D:\data\photos --peer 192.168.1.9 --port 7878
```

## 校验与报告

- 接收端：报告写到保存目录（`lfcopy-report-YYYYmmdd-HHMMSS.json`）。
- 发送端：报告写到当前工作目录。
- 报告同时回传给发送端，发送端展示的是**接收端的最终校验结果**。

主要字段：

| 字段 | 含义 |
| --- | --- |
| `direction` | `receive` / `send` |
| `peer` / `peer_name` | 对端地址与主机名 |
| `total_files` / `total_bytes` | 清单总量 |
| `ok_files` / `skipped_files` / `failed_files` | 成功 / 跳过 / 失败 |
| `chunks` | 实际传输的数据块数 |
| `retransmits` | 重传次数（接收端视角为收到的重复块） |
| `chunk_hash_failures` | 块校验失败次数（= 触发重传的 NACK 数） |
| `avg_mbps` | 平均吞吐（MiB/s） |
| `ok` | 是否全部通过 |
| `files[]` | 每文件 `path` / `size` / `status` / `blake3` / `error` |

片段示例：

```json
{
  "direction": "receive",
  "peer": "192.168.1.42:51820",
  "total_files": 1284,
  "total_bytes": 8412345678,
  "ok_files": 1284,
  "failed_files": 0,
  "chunks": 2005,
  "retransmits": 0,
  "chunk_hash_failures": 0,
  "avg_mbps": 213.7,
  "ok": true,
  "files": [
    { "path": "photos/IMG_0001.jpg", "size": 3120004, "status": "ok", "blake3": "…" }
  ]
}
```

## 协议与实现

### 帧格式

```
u32 body_len (LE)
u8  tag           1 = 控制消息(JSON)   2 = 数据块(二进制)
body
```

数据块体：`u32 file_idx | u64 offset | [u8;32] blake3 | data`。
控制消息（握手、清单、ACK/NACK、报告）用 JSON，单块数据走裸二进制，
既省序列化开销又好调试。

### 时序

```
发送端                                     接收端
  ── Hello { magic, proto, name, chunk } ──▶
                                （弹窗：同意 / 拒绝）
  ◀──────── HelloAck { accepted } ─────────
  ── Offer { root, files[], bytes } ──────▶ （弹窗：选择保存目录）
                                （校验路径 + 大小/时间戳预检）
  ◀──── OfferReady { dest, skip[] } ───────
  ── Chunk(idx, off, hash, data) ─────────▶  校验 → 写临时文件 → Ack
  ◀──────────── Ack { idx, end } ──────────    （失败则 Nack，触发重传）
  ◀──── FileDone { idx, hash } ────────────    （整文件哈希对账）
  ── TransferDone ───────────────────────▶
  ◀──────── Report { json } ───────────────
```

握手后连接不会立刻断开：可以连续发送多批文件，只有主动断开或对端掉线才结束。

### 滑动窗口与重传

- 发送端最多保留 `window` 个「已发未确认」的块，收到累计 `Ack{end}` 才释放。
- 接收端**按序写盘**：乱序到达的块先缓存（有上限），缺口补齐后连续写入，因此整文件哈希与文件内容顺序一致。
- 收到 `Nack` 时，发送端按偏移重读源文件并重发；不保留块副本，内存占用与块大小同阶。

### 为什么不用"传完再扫一遍盘"

用户要求"大量大文件"。二次扫盘有两个问题：

1. 刚写完的数据还在 page cache 里，读得飞快，校验结果**虚高**，不能证明数据真的落盘；
2. 等于再读一遍全量数据，时间成本翻倍。

LFCopy 的做法：写盘时同步累计哈希 + 结束时 `fsync`，再做一次两端整文件哈希对账。
`fsync` 之后读到的哈希才代表"磁盘上的数据"。

### 两个依赖取舍

- **哈希用 blake3 而非 sha2**：同样安全的强度下 blake3 有 SIMD 实现，吞吐约为 sha2 的 3–5 倍，
  在 4 MiB 块上几乎不成为瓶颈。
- **不用 memmap2**：这里是流式传输，mmap 并不能绕过磁盘读取；反而在源文件被截断时
  访问映射区会直接让进程崩溃（Windows 上是访问违例）。用普通 `read` 更安全，也便于控制内存。

## 针对"坑点"的取舍

| 坑点 | 处理方式 |
| --- | --- |
| 磁盘缓存的假校验 | 文件 `flush` 后 `sync_all()` 刷盘，再对账；`--no-fsync` 可关 |
| 稀疏 / 空洞文件 | 按实际字节传输（空洞读作 0）。内容正确，但目标端不再稀疏；需要保留稀疏性时可后续加 `SEEK_DATA`/`SEEK_HOLE` 支持 |
| 文件被占用 / 传输中被改 | 扫描时记录大小与时间戳；发送前重新 `stat` 比对，大小变化即判该文件失败并继续其他文件；结束后再确认一次大小 |
| 校验期间源文件变化 | 传输即校验，天然无"校验窗口"；若传输中源文件被改，两端哈希会不一致并如实报告为该文件失败 |
| 文件名编码 / 大小写 | 清单统一 `/` 分隔；按大小写不敏感去重（Windows 目标盘 `a.txt` 与 `A.txt` 是同一个文件）；非 UTF-8 名称跳过并告警 |
| 路径穿越 / 非法名 | 逐段校验，拒绝 `..`、绝对路径、盘符、`:`、控制字符、Windows 保留名与结尾空格/点 |
| 半成品被误认 | 写 `.<name>.lfcopy-part`，成功才 `rename`；中断则删除临时文件 |
| 大小不同的无效流量 | 接收端预检"大小 + 时间戳（±2s）"，一致则跳过并计入 `skipped_files` |

## 性能参考

本机回环（Loopback）传 1 GiB / 204 个文件（含 200 个小文件），release 构建，单连接：

| 配置 | 平均吞吐 |
| --- | --- |
| 默认（4 MiB 块，窗口 8，fsync 开） | ≈ 110 MiB/s |
| 4 MiB 块，窗口 8，`--no-fsync` | ≈ 293 MiB/s |
| 8 MiB 块，窗口 16，`--no-fsync` | ≈ 313 MiB/s |

默认配置下瓶颈是本机磁盘的实际落盘速度（1 GiB 全量 `fsync` 约 6 s）。
关掉 fsync 后 ≈300 MiB/s 基本是协议 + 哈希的 CPU 上限，主要开销在 blake3。
千兆局域网理论上限约 112 MiB/s，所以真实网络上瓶颈是链路而不是本工具。

## 开发

```powershell
cargo build            # 调试
cargo run --release    # 运行
cargo test             # 14 个测试
cargo clippy --all-targets -- -D warnings
cargo run --release -- --selftest     # 本机端到端自检
```

`--selftest` 会构造 6 个文件 / 16 MiB（含中文名、空文件、空目录、跨块大文件），
跑完第一轮后逐文件比对哈希，再跑第二轮验证"全部跳过"。

测试覆盖：

- `proto`：控制帧 / 数据块往返、超大块拒绝；
- `manifest`：路径穿越与保留名拒绝、大小写去重、临时树扫描；
- `tests_e2e`：**线路误码**（代理篡改一块数据 → NACK → 重传 → 结果一致）、
  恶意清单 `../` 拒绝、中文名 / 空文件 / 空目录还原。

调试：设置环境变量 `LFCOPY_TRACE=1`，会把发送/确认/落盘的每一步打到 stderr。

VS Code：仓库自带 `.vscode/`（构建/测试/自检任务、LLDB 调试配置、推荐扩展）。
按 `Ctrl+Shift+B` 构建，`F5` 调试，任务面板里有「自检」「截图自检」。

代码结构：

| 文件 | 职责 |
| --- | --- |
| `src/proto.rs` | 线协议：帧编解码、控制消息定义 |
| `src/manifest.rs` | 源目录遍历、清单构造、目标路径校验 |
| `src/sender.rs` | 发送会话：分块读取、滑动窗口、重传 |
| `src/receiver.rs` | 接收会话：逐块校验、按序落盘、刷盘、报告 |
| `src/net.rs` | Tokio 运行时、监听任务、会话注册表 |
| `src/events.rs` | 界面 ↔ 网络的任务通道与命令类型 |
| `src/gui/` | egui 界面、文件浏览器、中文字体 |
| `src/report.rs` | 报告结构与 JSON 输出 |
| `src/selftest.rs` | 本机端到端自检 |

## 已知限制

- **没有断点续传**：中断后重传会按"大小 + 时间戳"跳过已完整文件，但不支持半文件续传（临时文件会被清理）。
- **不保留稀疏文件**：内容一致，占用空间按实际大小计算。
- **单连接单流**：千兆网络下单流已足够；多流对机械盘反而更差。
- **不加密不压缩**：定位是可信局域网内的快速拷贝，公网请走 VPN。
- **无界面接收模式默认信任所有连接**，只建议在可信网络使用。

## 故障排查

| 现象 | 处理 |
| --- | --- |
| 连接超时 | 确认接收端已点「开始监听」；检查 Windows 防火墙是否放行该端口；`ipconfig` 确认同网段 |
| 端口被占用 | `netstat -ano \| findstr 7878`，或换端口 |
| 中文显示为方块 | 系统缺少 CJK 字体；装「微软雅黑」或 Noto Sans CJK。顶部右侧会显示当前使用的字体路径 |
| 接收后文件时间不对 | 属正常：时间戳按源文件设置，精度受目标文件系统限制 |
| 传到一半失败 | 查看日志区的红色行与报告里的 `error`；常见原因是源文件被占用或目标盘空间不足 |
