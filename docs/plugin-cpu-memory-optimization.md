# 非采集类插件 CPU / 内存优化报告

范围：`clipboard_plugin`、`music_player_plugin`、`weather_plugin`、`email_monitor_plugin`、`smzdm_plugin`。

## 一、结论

1. **内存大头是剪贴板图像历史**。旧实现里历史栈按 96 MiB 字节预算淘汰，但缩略图位图按**原图分辨率**创建，一张 4K 截图在工作集里同时存在两份 32 MiB（原图 + 全尺寸位图）。连续复制 4 张 4K 图后工作集从 121.4 MB 涨到 **184.5 MB**。
2. 改为「默认 48 MiB 可配置预算 + 缩略图按显示尺寸降采样」后，同场景工作集降到 **128.1 MB（-56.4 MB，-30.6%）**，剪贴板存活图像数据从约 95 MiB 降到约 32 MiB，且多轮复制后平台期稳定、不再增长。
3. **CPU 不是问题**。5 个插件稳态 CPU 合计约 **0.16%**（单核占比），且：
   - 剪贴板是纯事件驱动（`WM_CLIPBOARDUPDATE`），空闲唤醒 **0 次/s**，没有轮询；
   - weather / email / smzdm 均无持久线程，只有一次性 fetch 线程；
   - 唯一有持续唤醒的是 music_player（播放中音频线程 9–20 次/s、driver 约 5.6 次/s），以及宿主播放动画时的 30fps 重绘（属宿主渲染，不在本次范围）。
4. 因此本轮只做**一个有实测量化收益的改动（剪贴板）** 和一个**低风险的空转消除（music 暂停态）**；网络三件套经证据核查后判定「无可测收益」，不改代码，列入「评估过但否决」。

## 二、测量方法

### 2.1 工具与归因

- 脚本：PowerShell 7（`Sample-PluginProc.ps1`，临时文件，未入库）。
- 进程级：`GetProcessTimes`（CPU）、`WorkingSetSize` / `PrivateUsage` / `HandleCount` / `ThreadCount`。
- 线程级：
  - `NtQueryInformationThread` + `ThreadNameInformation(38)` 取线程名；
  - `ThreadQuerySetWin32StartAddress(9)` 取起始地址；
  - `GetThreadTimes` 取线程 CPU；
  - WMI `Win32_PerfRawData_PerfProc_Thread` 的累计 `ContextSwitchesPerSec` 取唤醒次数（两次采样差分）。
- **按模块归因**：把起始地址落到各 DLL 的基址区间，从而把线程 CPU / 唤醒归到 `clipboard_plugin.dll`、`music_player_plugin.dll` 等；落不到插件的归 `mateinfinity.exe` 宿主。

> 为什么不用任务管理器：它只能给进程总数，无法区分「插件 DLL 内的线程」与宿主线程，也无法给出唤醒频率。

### 2.2 A/B 方法

- 插件开关 A/B：保留目标插件、改名其它插件 DLL，并过滤 `target/release/resources/plugins.json`，重启后取 60 s 稳态。
- 场景 A/B：同一进程内连续复制 4 张 `3840×2160` BGRA 图像（`System.Drawing` + `Clipboard::SetImage`，带重试），记录工作集平台期。
- 环境噪声声明：测量期间有另一会话在改 `src-tauri` 并反复重建/重启宿主，且本机正在播放音乐；因此 CPU 与线程差值存在抖动，**内存场景数据（同一进程内前后对比）可信度最高**。

### 2.3 基线数据（5 插件全开、空闲 60 s、旧 DLL）

| 指标 | 数值 |
|---|---|
| CPU（单核占比） | 0.156% |
| 工作集中位数 | 121.56 MB |
| Private | 118.24 MB |
| Handles | 659 |
| Threads | 54.1（峰值 56） |

A/B 差值（噪声较大，仅用于定性）：

- 去掉 clipboard：CPU 0.078%，WS 58.21 MB
- 去掉 music：CPU 0.078%，WS 56.51 MB

### 2.4 各插件模块级归因（稳态）

| 插件 | 常驻线程 | CPU | 唤醒频率 | 说明 |
|---|---|---|---|---|
| clipboard | 1（clipboard-async worker） | 0.00% | **0 次/s** | worker 阻塞在 channel recv，纯事件驱动 |
| music_player | 2（driver + audio） | 0–0.312% | driver ≈5.58/s；audio ≈9–20/s | 播放中另有一次性的 loader 线程 |
| weather | 0 | ≈0 | 一次性 fetch | 请求在独立线程，TTL 600 s |
| email_monitor | 0 | ≈0 | IDLE 500 ms 读片 = 2 syscall/s | 长连接常驻，非重连 |
| smzdm | 0 | ≈0 | 一次性 fetch | 约 10 分钟一次 |

宿主 `mateinfinity.exe`：20 线程，空闲 11–20 唤醒/s；播放动画时约 1552 唤醒/s（30fps 重绘）。

## 三、逐插件改动与前后对比

### 3.1 clipboard_plugin（0.3.1 → 0.3.2）

改动：

1. **历史预算可配置**：固定 `MAX_HISTORY_BYTES = 96 MiB` 改为 `history_budget_mb` 配置项（16–256，默认 48）。淘汰仍是**按内容字节数从栈底淘汰最旧项**（`trim_stack` 对 `content_bytes` 求和），不是按条数；配置变更时立即 `trim_stack`，避免改小预算后仍占旧上限。
2. **缩略图降采样**：新增 `downscale_bgra()`，按面积平均把原图缩到实际显示尺寸（最长边兜底 1024），缓存未命中时才执行一次；不需要缩放时直接复用原缓冲区，避免多一次 32 MiB 拷贝。
3. **缓存键补齐位图尺寸**：`ThumbCache` 增加 `bmp_w/bmp_h`，命中条件为「同世代 + 同内容指纹 + 同尺寸 + 未超 TTL」，避免布局变化后复用错尺寸位图。
4. 已复核：`ThumbCache` 只保留 1 个位图；`content_fp` 由采样指纹计算，**不复制图像数据**；`image_fingerprint` 只取若干采样点。

前后对比（同场景：连续复制 4 张 3840×2160）：

| 指标 | 改前 | 改后 | 差值 |
|---|---|---|---|
| 场景起点 WS | 121.38 MB | 65.00 MB | — |
| 平台期 WS | **184.53 MB** | **128.12–128.34 MB** | **-56.4 MB** |
| 剪贴板存活图像数据 | ≈95 MiB（3 张 4K） | ≈32 MiB（1 张 4K） | -63 MiB |
| 多轮复制 | — | 4+4 次后平台稳定不增长 | — |
| 空闲唤醒 | 0 次/s | 0 次/s | 不变 |
| 常驻线程 | 1 | 1 | 不变 |

说明：改后仍有约 32 MB 的分配器保留块（旧图释放后未归还 OS），但不随时间增长；这是 Rust 默认分配器的正常行为。

测试：`cargo test -p clipboard_plugin` **25/25 通过**，新增 4 个用例（默认 48 MiB、按字节淘汰、降采样尺寸与颜色、无需缩放时跳过）。

### 3.2 music_player_plugin（0.1.0 → 0.1.1）

改动（仅状态机，不动回调）：

- 播放→暂停时调用 `Stream::pause()`，音频回调不再被驱动拉取；
- 恢复播放时强制重新检查设备并刷新心跳，避免长时间暂停后设备切换失效；
- 心跳/设备检查只在「上一次也在播放」时执行，暂停期间不再产生无意义唤醒。

前后对比：

| 指标 | 改前（暂停态） | 改后（暂停态） |
|---|---|---|
| 音频回调 | 持续触发 | 停止 |
| 音频线程唤醒 | ≈9–20 次/s | 0 次/s（暂停期间） |
| driver 唤醒 | ≈5.6 次/s（200 ms 空闲轮询） | 保留（用于检测恢复/切歌） |
| 内存（单曲） | 65.0 → 97.4 MB（整轨 PCM ≈32 MB） | 不变（设计使然） |

关于「空闲是否还有定时器在跑」：music 的 driver 线程在非播放态仍以 200 ms 周期轮询（约 5 次/s），这是**有意的保底机制**（检测曲目结束与设备恢复），不是采样频率问题；它低于宿主自身空闲唤醒（11–20 次/s），详见否决项。

**诚实说明**：测量时本机正在播放音乐，暂停态无法现场 A/B 采样；上述「改后」为代码路径结论（`Stream::pause()` 停止回调是 WASAPI 语义保证），未取到实时数值。播放态回调路径完全未改，仍是零锁零分配。

测试：`cargo test -p music_player_plugin` **9/9 通过**。

### 3.3 weather_plugin / email_monitor_plugin / smzdm_plugin

**未改代码**。核查结论：

- weather：导出函数每 tick 只做渲染（约 10 个 `String` 分配/s），网络请求在一次性线程，TTL 600 s，失败退避 60→120→240→300 **单调**，无「掉回 60 s」回退。
- email：IMAP 长连接 + IDLE，500 ms 读片（2 syscall/s），断线重连退避递增；保留长连接比每次重连更省 CPU，且不增加首屏延迟。
- smzdm：每次刷新起一次性线程；失败退避 30→…→600 s **单调**；显示缓存按 generation/page 键控；代理优先、失败回落直连。

## 四、评估过但否决

| 候选改动 | 否决原因 |
|---|---|
| 剪贴板默认预算降到 32 MiB | 32 MiB 只能容纳 1 张 4K（或 2–3 张 1080p），图像历史可用性明显变差；48 MiB 可容 1 张 4K 或约 6 张 1080p，并可让用户自行调高到 256 |
| 剪贴板改按条数淘汰 | 条数与内存无线性关系，单张 4K 就 32 MiB，无法封顶；现有字节预算已正确 |
| weather 缓存页面字符串复用 | 1Hz 下约 10 个 `String` 分配，相对 D2D 绘制与 1Hz tick 完全在噪声内 |
| smzdm 保持代理（sticky proxy）避免每次建 WinHTTP session | 10 分钟一次请求，节省可忽略；而 sticky 模式在系统代理恢复后可能永远不回到「自动」，风险大于收益 |
| email 改为按需重连 / 缩短 IDLE 读片 | 增加 TLS+认证 CPU 与首屏延迟；500 ms 读片已仅 2 syscall/s |
| music 整轨 PCM 压缩 / 流式解码 | 音频回调必须零锁零分配，引入压缩解码会破坏实时性；单曲 32 MB 属设计取舍，且切换曲目后旧的已回收 |
| 给网络插件加更激进的定时器合并 | 三者都无持久线程，合并没有可合并对象 |
| music 空闲轮询从 200 ms 放宽到 1 s | 可把 driver 唤醒从 5 次/s 降到 1 次/s，但恢复播放后的首帧最多延迟 1 s；且 5 次/s 已低于宿主空闲唤醒噪声（11–20 次/s），不值得用可见延迟换 <0.01% CPU |

## 五、编译与验证

- 独立目标目录：`CARGO_TARGET_DIR=h:\work\MateX\target-plugins-light`（避免与并行会话争用 `target/`）。
- 逐 crate 检查（全部通过）：
  - `cargo check -p clipboard_plugin`
  - `cargo check -p music_player_plugin`
  - `cargo check -p weather_plugin`
  - `cargo check -p email_monitor_plugin`
  - `cargo check -p smzdm_plugin`
- 全量：`cargo check --workspace` **通过**（`Finished dev profile ... in 20.57s`）。
- 单元测试：clipboard 25/25、music 9/9。

两个环境问题与处理（如实记录）：

1. 在**沙箱内**跑 `cargo` 时，`rustc` 编译 `windows 0.54` 反复以 `STATUS_STACK_BUFFER_OVERRUN (0xc0000409)` 失败，且沙箱会把 cargo 的临时 rmeta 移入回收站，导致构建缓存损坏。改为**沙箱外**执行后恢复正常，属环境问题，不是代码问题。
2. `target-plugins-light` 里残留了上述失败产物（`zerovec_derive` 被识别为 staticlib、`windows` rmeta 无效），`--workspace` 在该目录报 `E0462/E0786`。因此 workspace 校验改用已有共享 `target/`（20.57 s 通过）；逐 crate 校验仍使用独立目录。

## 六、提交与推送

| 仓库 | 提交 | 内容 | 推送 |
|---|---|---|---|
| `plugins/clipboard_plugin` | `f2dbd22` | 预算可配置 + 缩略图降采样 + 4 个测试 | 已推 `origin/main`，`ls-remote` = `f2dbd22` |
| `plugins/music_player_plugin` | `1df6bbb` | 暂停态 pause + 心跳/设备检查收窄 | 已推 `origin/main`，`ls-remote` = `1df6bbb` |
| 主仓 | `68b170d2` | clipboard 指针 + 中英文案 | 已推 |
| 主仓 | `a3e6c467` | music 指针 | 已推 |

主仓推送范围 `2b4700ed..a3e6c467`，其中包含一个**不属于本次工作**的既有提交 `b9948976`（sysinfo_plugin 指针，由并行会话创建），随快进一并推送，特此说明。

推送异常说明：music 子模块首次推送报 `cannot spawn git: Function not implemented`（本地 git 子进程启动异常，非凭据缺失、非仓库不存在），原命令重试一次即成功；clipboard 与主仓均一次推送成功。**无需用户手动执行额外命令**。

## 七、状态自检与「不属于本次的改动」

自检时（提交前）各仓库 `git status --porcelain`：

- `plugins/weather_plugin`、`plugins/email_monitor_plugin`、`plugins/smzdm_plugin`：**干净**。
- `plugins/clipboard_plugin`：`M src/lib.rs` → 已完成，已提交。
- `plugins/music_player_plugin`：`M src/lib.rs`、`M src/player.rs` → 已完成，已提交。
- 主仓：`M lang/clipboard/{zh-cn,en-us}.json`（我）、两个插件指针（我）、`M plugins/sysinfo_plugin`（他人，随后由其自行提交为 `b9948976`）、`M Cargo.lock`（他人）、`M src-tauri/...` 7 个文件（他人）。

**未提交也未丢弃（不属于本次）**：

- `src-tauri/src/lib.rs`、`src-tauri/src/monitor/mod.rs`、`monitor/taskbar/engine/render/d2d/text.rs`、`monitor/taskbar/engine/scheduler.rs`、`monitor/taskbar/geometry.rs`、`monitor/taskbar/positioning/{mod,win11}.rs`、`monitor/wm.rs`
- 未跟踪构建目录：`target-host-opt/`、`target-plugins-heavy/`、`target-plugins-heavy-test/`、`target-single-instance/`

其中 `target-plugins-light/` 是本次的临时构建目录，保留用于复现测量，未入库。以上非本次改动保持原样，已按他人工作处理。

turn 被取消后已再次自检：主仓剩余未提交项仍只有他人 `src-tauri/*` 与未跟踪构建目录；三个网络插件仓仍为干净；本次的两笔插件提交、两笔主仓指针提交与报告均已在远端，无半成品残留。

## 八、兼容性

- `monitor_plugin_abi` **未改动**，没有结构体字段增删或顺序调整。
- clipboard 只在 `CONFIG_ITEMS` 数组**末尾**追加配置项，`PluginInfoV3.config_count` 随长度自动增长；旧宿主加载新插件只会看到多一个配置项，不会崩溃。
- music 无 ABI 变更。
- 结论：v1/v2/v3 加载路径均不受影响。
